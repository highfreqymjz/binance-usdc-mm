//! Closed-loop replay of the whole production decision path on a Binance
//! USD-M recording (FINAL_SYSTEM_DESIGN 14, items 9 and 10; 16.4): the
//! recording's public messages, verbatim and in the recorder's receive
//! order and time, go through the production [`Session`] into the
//! production [`Engine`]; the engine holds a model release and decides
//! (`Session` → `observe_model` → `decide_continuous`); the commands it
//! prepares are taken with `take_command` and executed by a simulated venue
//! against the book the production decoder rebuilt from the recording;
//! fills and receipts come back as canonical private frames through the
//! same session entry ([`Session::canonical`]) every adapter uses.
//!
//! The simulated venue:
//! - a post, cancel, amend or reduce reaches it `place_latency_ms` /
//!   `cancel_latency_ms` after it was taken; its reports reach the engine
//!   `report_latency_ms` later. A resting order can fill until its cancel
//!   has reached the venue.
//! - a post that would cross on arrival is rejected (post-only).
//! - queue: an own order joins behind the level's visible quantity at its
//!   arrival (`back`) or ahead of it (`front`); only trades at its price
//!   eat into the quantity ahead (cancels never advance it), and a trade
//!   through its price, or the opposite touch crossing it, fills it whole.
//!   The two bounds bracket the unknown own queue position. Trade size is
//!   the aggregate trade's non-RPI quantity (`nq`) when given.
//! - maker fills pay `maker_fee_millibp`; reduce orders sweep the book
//!   and pay `taker_fee_millibp`.
//!
//! Wealth is kept by the venue, identically for every strategy (cash plus
//! position at the book mid), and at the end the position is closed by
//! sweeping the last valid book with the taker fee. The release's own
//! engine ledger is reported next to it as a cross-check.
//!
//! What the replay supplies that a live service would read from the
//! account (each stated as an assumption in the report): account health
//! (equity at the ledger's own wealth, refreshed whenever the scheduler
//! asks for it and no command is in flight), deadman renewals confirmed
//! at once, and one complete reconciliation at the start. Hypothetical
//! orders have no market impact. Not verified against the live venue.
use crate::{
    Result,
    binance_recording::{Reader, Record},
    execution::Binding,
    observation_bridge::ModelRelease,
    session::Session,
};
use mm_core::joint::parametric::{OrderPending, SideState};
use mm_core::{
    engine::{AccountHealth, CommandStatus, Config, Engine, Event, Receipt, Work},
    input::{Fact, Frame},
    joint::control::Action,
    request_budget::{CounterSnapshot, TimeRange},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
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
    /// Keep every recorded event line (`RunReport::events_log`).
    #[serde(default)]
    pub log_events: bool,
    /// Hypothetical, not part of the release: also run the release with
    /// this outage contract (`ModelRelease::recovery`), so that a state
    /// outside the value support withdraws quotes and rewarms instead of
    /// latching a model fault for the rest of the run.
    #[serde(default)]
    pub release_recovery: Option<mm_core::contracts::ModelRecovery>,
    /// Diagnostic only (the structural error estimate), never a gate: at
    /// every release decision, each post candidate of the decided state is
    /// also simulated on its own copy of the venue under the run's queue
    /// bound, without reaching the kernel; at the next decision its
    /// marked wealth change plus the model value of the state it would
    /// have reached is compared with the candidate's model value Q̂
    /// (`counterfactual` in the release report). A counterfactual
    /// estimate, not own-fill evidence.
    #[serde(default)]
    pub counterfactual_diagnostic: bool,
    /// The release's value horizon (template `numerical.end - start`):
    /// the bound accumulates one review's residual over it.
    #[serde(default)]
    pub counterfactual_horizon_seconds: f64,
    /// With the diagnostic: also follow one post candidate per side at
    /// most every this many ms for `counterfactual_horizon_seconds`, and
    /// report each as a row (`Counterfactual::windows`): the state it was
    /// decided in, Q̂, and what the simulated order did over the horizon.
    /// 0: no windows.
    #[serde(default)]
    pub counterfactual_window_every_ms: u64,
    /// DIAGNOSTIC, NOT FOR PRODUCTION: also run `release_point_estimate`
    /// under each queue bound: the same release and kernel feed, but its
    /// orders are chosen in the replay, not by the kernel: at each release
    /// review the action with the largest model value Q̂ at the strategy's
    /// own execution state, a post only when its point estimate beats the
    /// no-new-risk value (Q̂(a) − Ŵ > 0, no error bound). Its orders never
    /// reach the kernel. Execution, latency, queue bounds and accounting as
    /// for every strategy.
    #[serde(default)]
    pub point_estimate_diagnostic: bool,
    /// Hypothetical outage contract for that run only (stated in its
    /// report), when the release's own one runs out on the recording.
    #[serde(default)]
    pub point_estimate_recovery: Option<mm_core::contracts::ModelRecovery>,
    /// Only the point-estimate diagnostic (no release-as-released runs).
    #[serde(default)]
    pub point_estimate_only: bool,
    /// Baseline, not part of any release: also run `fixed_spread_ticker`,
    /// the fixed-spread rule on the instrument's real-time `bookTicker`
    /// touch instead of the `depth@100ms` book's (still one passive order
    /// per side; an order no longer at the ticker touch is cancelled and
    /// re-posted there). Matching stays on the depth book and trades.
    #[serde(default)]
    pub fixed_ticker: bool,
    /// Offline research: deliver the aggregate trades at their exchange
    /// trade time plus this lag (ms) instead of their receive time
    /// ([`crate::binance_recording::Reader::with_market_retime`]), so that
    /// a fill is not dated after a faster stream already showed it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub market_retime_lag_ms: Option<f64>,
}
impl Options {
    pub fn validate(&self) -> Result<()> {
        if !(self.place_latency_ms >= 0.0
            && self.cancel_latency_ms >= 0.0
            && self.report_latency_ms >= 0.0)
            || self.taker_fee_millibp < 0
            || self.fixed_lots <= 0
            || self.fixed_maximum_inventory_lots < self.fixed_lots
            || self.block_ms == 0
            || self.queues.is_empty()
            || self.bootstrap_block_lengths.is_empty()
        {
            return Err("invalid sim-replay options".into());
        }
        Ok(())
    }
}

fn ms_ns(ms: f64) -> u64 {
    (ms * 1e6).round() as u64
}

/// Money conversion of the contract.
#[derive(Clone, Copy)]
struct Money {
    /// money atoms = price_atoms * quantity_atoms * num / den
    num: i128,
    den: i128,
}
impl Money {
    fn of(contract: &mm_core::contracts::Contract) -> Self {
        let u = contract.units();
        let e = i32::from(contract.money_decimals)
            - i32::from(u.price_decimals)
            - i32::from(u.quantity_decimals);
        let (mut num, mut den) = (
            contract.multiplier_numerator,
            contract.multiplier_denominator,
        );
        if e >= 0 {
            num *= 10i128.pow(e as u32);
        } else {
            den *= 10i128.pow((-e) as u32);
        }
        Self { num, den }
    }
    fn notional(&self, price: i64, quantity: i64) -> i128 {
        i128::from(price) * i128::from(quantity) * self.num / self.den
    }
    /// Fee in money atoms, rounded up (a cost).
    fn fee(&self, price: i64, quantity: i64, millibp: i64) -> i128 {
        let n = self.notional(price, quantity).abs() * i128::from(millibp);
        let d = 10_000_000i128;
        if n >= 0 { (n + d - 1) / d } else { n / d }
    }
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
enum Arrival {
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
    },
    Receipt(Receipt),
}

/// The simulated venue and its wealth account.
struct Venue {
    queue: QueueBound,
    money: Money,
    maker_fee_millibp: i64,
    taker_fee_millibp: i64,
    place_ns: u64,
    cancel_ns: u64,
    report_ns: u64,
    arrivals: BTreeMap<(u64, u64), Arrival>,
    reports: BTreeMap<(u64, u64), Report>,
    resting: Vec<Resting>,
    /// Orders the venue has finished (filled, cancelled, rejected).
    done: BTreeMap<u64, (i64, i64)>,
    seq: u64,
    trade_id: u64,
    cash: i128,
    position: i64,
    fees: i128,
    maker_fills: u64,
    taker_fills: u64,
    volume: i64,
    rejected_posts: u64,
    /// Running sha256 over every command, report and decision of the run
    /// in order (`record`): two runs of the same artifact, inputs, options
    /// and seed must agree; the event logs locate the first divergence.
    digest: Sha256,
    events: u64,
    log: Option<Vec<String>>,
}
impl Venue {
    fn new(queue: QueueBound, money: Money, options: &Options) -> Self {
        Self {
            queue,
            money,
            maker_fee_millibp: options.maker_fee_millibp,
            taker_fee_millibp: options.taker_fee_millibp,
            place_ns: ms_ns(options.place_latency_ms),
            cancel_ns: ms_ns(options.cancel_latency_ms),
            report_ns: ms_ns(options.report_latency_ms),
            arrivals: BTreeMap::new(),
            reports: BTreeMap::new(),
            resting: vec![],
            done: BTreeMap::new(),
            seq: 0,
            trade_id: 0,
            cash: 0,
            position: 0,
            fees: 0,
            maker_fills: 0,
            taker_fills: 0,
            volume: 0,
            rejected_posts: 0,
            digest: Sha256::new(),
            events: 0,
            log: options.log_events.then(Vec::new),
        }
    }
    fn next(&mut self) -> u64 {
        self.seq += 1;
        self.seq
    }
    /// An empty venue with the same queue, fees and latencies, holding the
    /// arrivals already submitted (a window follows the same post).
    fn clone_fresh(&self) -> Self {
        Self {
            queue: self.queue,
            money: self.money,
            maker_fee_millibp: self.maker_fee_millibp,
            taker_fee_millibp: self.taker_fee_millibp,
            place_ns: self.place_ns,
            cancel_ns: self.cancel_ns,
            report_ns: self.report_ns,
            arrivals: self.arrivals.clone(),
            reports: BTreeMap::new(),
            resting: vec![],
            done: BTreeMap::new(),
            seq: self.seq,
            trade_id: 0,
            cash: 0,
            position: 0,
            fees: 0,
            maker_fills: 0,
            taker_fills: 0,
            volume: 0,
            rejected_posts: 0,
            digest: Sha256::new(),
            events: 0,
            log: None,
        }
    }
    fn record(&mut self, line: String) {
        self.digest.update(line.as_bytes());
        self.digest.update(b"\n");
        self.events += 1;
        if let Some(log) = &mut self.log {
            log.push(line);
        }
    }
    fn submit(&mut self, now: u64, arrival: Arrival) {
        self.record(format!("{now} submit {arrival:?}"));
        let delay = match arrival {
            Arrival::Cancel { .. } => self.cancel_ns,
            _ => self.place_ns,
        };
        let k = (now + delay, self.next());
        self.arrivals.insert(k, arrival);
    }
    fn report(&mut self, at: u64, report: Report) {
        self.record(format!("{} report {report:?}", at + self.report_ns));
        let k = (at + self.report_ns, self.next());
        self.reports.insert(k, report);
    }
    fn book_fill(
        &mut self,
        at: u64,
        order_id: u64,
        side: i8,
        price: i64,
        quantity: i64,
        maker: bool,
    ) {
        let fee = self.money.fee(
            price,
            quantity,
            if maker {
                self.maker_fee_millibp
            } else {
                self.taker_fee_millibp
            },
        );
        self.cash -= i128::from(side) * self.money.notional(price, quantity) + fee;
        self.position += i64::from(side) * quantity;
        self.fees += fee;
        self.volume += quantity;
        if maker {
            self.maker_fills += 1;
        } else {
            self.taker_fills += 1;
        }
        self.trade_id += 1;
        let trade_id = self.trade_id;
        self.report(
            at,
            Report::Fill {
                order_id,
                trade_id,
                side,
                quantity,
                price,
                fee,
            },
        );
    }
    fn wealth(&self, mid2: Option<i64>) -> Option<i128> {
        // mid2 = bid + ask (twice the mid), to stay exact.
        let m = mid2?;
        Some(self.cash + self.money.notional(m, self.position) / 2)
    }
    /// Arrivals due by `now`, against `book`.
    fn arrive(&mut self, now: u64, book: &mm_core::facts::Book) {
        while let Some((&(t, s), _)) = self.arrivals.first_key_value() {
            if t > now {
                break;
            }
            let arrival = self.arrivals.remove(&(t, s)).unwrap();
            self.apply_arrival(t, arrival, book);
        }
    }
    fn receipt(
        &mut self,
        at: u64,
        command_id: u64,
        accepted: bool,
        total: i64,
        filled: i64,
        terminal: bool,
    ) {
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
        );
    }
    fn apply_arrival(&mut self, t: u64, arrival: Arrival, book: &mm_core::facts::Book) {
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
                    self.rejected_posts += 1;
                    self.done.insert(order_id, (total, 0));
                    self.receipt(t, command_id, false, total, 0, true);
                    return;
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
                self.receipt(t, command_id, true, total, 0, false);
            }
            Arrival::Cancel {
                command_id,
                order_id,
            } => {
                if let Some(i) = self.resting.iter().position(|r| r.order_id == order_id) {
                    let r = self.resting.remove(i);
                    self.done.insert(order_id, (r.total, r.filled));
                    self.receipt(t, command_id, true, r.total, r.filled, true);
                } else if let Some(&(total, filled)) = self.done.get(&order_id) {
                    // Already finished: the order status proves it.
                    self.receipt(t, command_id, true, total, filled, true);
                } else {
                    self.receipt(t, command_id, false, 0, 0, true);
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
                        self.receipt(t, command_id, false, old, filled, false);
                        return;
                    }
                    let ahead = ahead_new(self, side);
                    let r = &mut self.resting[i];
                    r.price = price;
                    r.total = total;
                    r.ahead = ahead;
                    let filled = r.filled;
                    self.receipt(t, command_id, true, total, filled, false);
                } else {
                    let (old, filled) = self.done.get(&order_id).copied().unwrap_or((0, 0));
                    self.receipt(t, command_id, false, old, filled, true);
                }
            }
            Arrival::Reduce {
                command_id,
                side,
                total,
                limit,
            } => {
                let mut left = total;
                let mut filled = 0;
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
                        self.book_fill(t, command_id, side, p, take, false);
                        left -= take;
                        filled += take;
                    }
                }
                self.receipt(t, command_id, true, total, filled, true);
            }
        }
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
    fn trade(&mut self, t: u64, taker: i8, price: i64, quantity: i64) {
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
            let remaining = r.total - r.filled;
            let q = if through {
                remaining
            } else if price == r.price {
                let avail = (quantity - r.ahead).max(0);
                r.ahead = (r.ahead - quantity).max(0);
                avail.min(remaining)
            } else {
                0
            };
            if q > 0 {
                r.filled += q;
                fills.push((r.order_id, r.side, r.price, q));
            }
        }
        self.finish_fills(t, fills);
    }
    /// The opposite touch at or through a resting price fills it.
    fn cross(&mut self, t: u64, book: &mm_core::facts::Book) {
        if book.invalid.is_some() {
            return;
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
        self.finish_fills(t, fills);
    }
    fn finish_fills(&mut self, t: u64, fills: Vec<(u64, i8, i64, i64)>) {
        for (order_id, side, price, q) in fills {
            self.book_fill(t, order_id, side, price, q, true);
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
    }
    /// Reports due by `now`, in order.
    fn due(&mut self, now: u64) -> Vec<(u64, Report)> {
        let mut out = vec![];
        while let Some((&(t, s), _)) = self.reports.first_key_value() {
            if t > now {
                break;
            }
            out.push((t, self.reports.remove(&(t, s)).unwrap()));
        }
        out
    }
    fn next_event(&self) -> Option<u64> {
        let a = self.arrivals.first_key_value().map(|(k, _)| k.0);
        let r = self.reports.first_key_value().map(|(k, _)| k.0);
        match (a, r) {
            (Some(a), Some(r)) => Some(a.min(r)),
            (a, r) => a.or(r),
        }
    }
}

fn counterfactual_summary(
    diag: &Diagnostic,
    start: u64,
    options: &Options,
    horizon: f64,
) -> Counterfactual {
    let n = diag.residuals.len();
    let mut out = Counterfactual {
        residuals: n,
        unsupported: diag.unsupported,
        horizon_seconds: horizon,
        windows: diag.done_windows.clone(),
        ..Default::default()
    };
    if n == 0 {
        return out;
    }
    out.mean_residual_money = diag.residuals.iter().map(|r| r.1).sum::<f64>() / n as f64;
    out.mean_review_seconds = diag.residuals.iter().map(|r| r.3).sum::<f64>() / n as f64;
    for side in [1i8, -1] {
        let v: Vec<f64> = diag
            .residuals
            .iter()
            .filter(|r| r.2 == side)
            .map(|r| r.1)
            .collect();
        if !v.is_empty() {
            out.mean_residual_by_side.insert(
                if side > 0 { "bid" } else { "ask" }.into(),
                v.iter().sum::<f64>() / v.len() as f64,
            );
        }
    }
    let block = options.block_ms * 1_000_000;
    let mut blocks: BTreeMap<u64, (f64, usize)> = BTreeMap::new();
    for r in &diag.residuals {
        let e = blocks.entry((r.0 - start) / block).or_default();
        e.0 += r.1;
        e.1 += 1;
    }
    let means: Vec<f64> = blocks.values().map(|(s, c)| s / *c as f64).collect();
    let mut widest: Option<f64> = None;
    for &l in &options.bootstrap_block_lengths {
        if let Some((lo, hi)) = crate::passive_replay::circular_block_bootstrap_95(
            &means,
            l,
            options.bootstrap,
            options.seed,
        ) {
            let q = lo.abs().max(hi.abs());
            out.upper_abs_mean_by_block_length.insert(l, q);
            widest = Some(widest.map_or(q, |w: f64| w.max(q)));
        }
    }
    if let Some(w) = widest
        && out.mean_review_seconds > 0.0
        && horizon > 0.0
    {
        out.bound_money = Some(w * (horizon / out.mean_review_seconds).max(1.0));
    }
    out
}

impl Default for Point {
    fn default() -> Self {
        Self {
            position: 0,
            side: [None, None],
            next_id: 0,
            advantage: BTreeMap::new(),
            markouts: vec![],
            realized: vec![],
            posts: 0,
            cancels: 0,
            unsupported: 0,
            reviews: 0,
            positive_reviews: 0,
            max_post_minus_w: f64::NEG_INFINITY,
            max_post_minus_v: f64::NEG_INFINITY,
            post_minus_w: vec![],
            gate_would_admit: 0,
        }
    }
}
impl Point {
    fn on_report(&mut self, report: &Report, now: u64, horizon_ns: &u64) {
        match report {
            Report::Fill {
                order_id,
                side,
                quantity,
                price,
                ..
            } => {
                self.position += i64::from(*side) * quantity;
                let advantage = self.advantage.get(order_id).map_or(f64::NAN, |a| a.0);
                self.markouts
                    .push((now + horizon_ns, *side, *price, *quantity, advantage));
                // One-lot orders: a fill completes the order.
                for s in &mut self.side {
                    if s.is_some_and(|(id, _, _)| id == *order_id) {
                        *s = None;
                    }
                }
            }
            Report::Receipt(r) => {
                for s in &mut self.side {
                    if let Some((id, price, o)) = *s
                        && id == r.command_id
                    {
                        *s = if !r.accepted || r.terminal {
                            None
                        } else if o == PointOrder::Pending {
                            Some((id, price, PointOrder::Resting))
                        } else {
                            Some((id, price, o))
                        };
                    }
                }
            }
        }
    }
    fn report(&self) -> PointReport {
        let edges = [f64::NEG_INFINITY, 0.0, 1e-6, 1e-5, 1e-4, f64::INFINITY];
        let by_advantage = edges
            .windows(2)
            .map(|w| {
                let v: Vec<f64> = self
                    .realized
                    .iter()
                    .filter(|(a, _)| *a > w[0] && *a <= w[1])
                    .map(|(_, r)| *r)
                    .collect();
                serde_json::json!({"advantage_above": w[0], "advantage_at_most": w[1],
                    "fills": v.len(),
                    "mean_markout_usdc": if v.is_empty() { None } else { Some(v.iter().sum::<f64>() / v.len() as f64) }})
            })
            .collect();
        PointReport {
            label: "DIAGNOSTIC: no error gate, point estimate Q - W > 0; not usable in production"
                .into(),
            posts: self.posts,
            cancels: self.cancels,
            unsupported: self.unsupported,
            reviews: self.reviews,
            positive_reviews: self.positive_reviews,
            gate_would_admit: self.gate_would_admit,
            max_post_minus_w: self.max_post_minus_w,
            max_post_minus_v: self.max_post_minus_v,
            post_minus_w_quantiles: {
                let mut v = self.post_minus_w.clone();
                v.sort_by(f64::total_cmp);
                [0.01, 0.05, 0.5, 0.95, 0.99]
                    .iter()
                    .filter(|_| !v.is_empty())
                    .map(|q| v[((v.len() - 1) as f64 * q).round() as usize])
                    .collect()
            },
            by_advantage,
        }
    }
}

/// Twice the mid of a valid book.
fn mid2(book: &mm_core::facts::Book) -> Option<i64> {
    if book.invalid.is_some() {
        return None;
    }
    let b = book.bids.last_key_value()?.0;
    let a = book.asks.first_key_value()?.0;
    Some(b + a)
}

/// Close `position` by sweeping `book` with the taker fee; money atoms
/// received (negative: paid), and whether the visible depth covered it.
fn liquidation(
    book: &mm_core::facts::Book,
    money: Money,
    position: i64,
    taker: i64,
) -> (i128, bool) {
    if position == 0 {
        return (0, true);
    }
    let side = if position > 0 { -1i8 } else { 1 };
    let levels: Vec<(i64, i64)> = if side > 0 {
        book.asks.iter().map(|(p, q)| (*p, *q)).collect()
    } else {
        book.bids.iter().rev().map(|(p, q)| (*p, *q)).collect()
    };
    let mut left = position.abs();
    let mut cash = 0i128;
    let mut last = None;
    for (p, q) in levels {
        let take = left.min(q);
        cash += -i128::from(side) * money.notional(p, take) - money.fee(p, take, taker);
        left -= take;
        last = Some(p);
        if left == 0 {
            return (cash, true);
        }
    }
    let p = last.unwrap_or(0);
    cash += -i128::from(side) * money.notional(p, left) - money.fee(p, left, taker);
    (cash, false)
}

/// Bookkeeping common to every strategy run.
#[derive(Debug, Clone, Default, Serialize)]
pub struct RunReport {
    pub strategy: String,
    pub queue: QueueBound,
    /// Net wealth change after fees and the closing sweep, USDC.
    pub net_usdc: f64,
    pub net_before_close_usdc: f64,
    pub close_usdc: f64,
    pub close_covered: bool,
    pub fees_usdc: f64,
    pub maker_fills: u64,
    pub taker_fills: u64,
    pub volume_lots: f64,
    pub rejected_posts: u64,
    pub final_position_lots: f64,
    /// Share of receive time at each inventory (lots).
    pub inventory_time_share: BTreeMap<String, f64>,
    /// (seconds since start, position lots) at each change.
    pub inventory_path: Vec<(f64, f64)>,
    /// Marked wealth at the end of each hour (USDC), before the close.
    pub hourly_wealth_usdc: Vec<f64>,
    /// Wealth change of each accounting block (USDC); the close is in the last.
    #[serde(skip)]
    pub blocks: Vec<f64>,
    pub commands: BTreeMap<String, u64>,
    pub release: Option<ReleaseRun>,
    pub events: u64,
    pub event_digest: String,
    #[serde(skip)]
    pub events_log: Vec<String>,
}
#[derive(Debug, Clone, Default, Serialize)]
pub struct ReleaseRun {
    pub decisions: u64,
    pub choices: BTreeMap<String, u64>,
    /// Decisions by the gate's bound: `epsilon_unknown` (an unknown error
    /// term: no new risk) or `epsilon_known`; and the range of the known
    /// bound B_V + B_W (USDC).
    pub gate: BTreeMap<String, u64>,
    pub epsilon_min: Option<f64>,
    pub epsilon_max: Option<f64>,
    /// The engine ledger's trading wealth change at the last mark (USDC),
    /// before the close: the cross-check of the venue's account.
    pub engine_wealth_usdc: Option<f64>,
    pub engine_position_lots: f64,
    pub halts: Vec<String>,
    pub model_fault: Option<String>,
    pub work: BTreeMap<String, u64>,
    /// Seconds from the start of the replay to the model fault, if any.
    pub fault_after_s: Option<f64>,
    pub model_outages: u64,
    pub recovery: Option<mm_core::contracts::ModelRecovery>,
    pub counterfactual: Option<Counterfactual>,
    pub point_estimate: Option<PointReport>,
    pub refused: BTreeMap<String, u64>,
}

struct Tracker {
    start: u64,
    block_ns: u64,
    block_end: u64,
    last_wealth: i128,
    blocks: Vec<f64>,
    hour_end: u64,
    hourly: Vec<f64>,
    last_t: u64,
    last_pos: i64,
    time_at: BTreeMap<i64, u64>,
    path: Vec<(f64, f64)>,
}
impl Tracker {
    fn new(start: u64, block_ns: u64) -> Self {
        Self {
            start,
            block_ns,
            block_end: start + block_ns,
            last_wealth: 0,
            blocks: vec![],
            hour_end: start + 3_600_000_000_000,
            hourly: vec![],
            last_t: start,
            last_pos: 0,
            time_at: BTreeMap::new(),
            path: vec![(0.0, 0.0)],
        }
    }
    fn observe(&mut self, t: u64, venue: &Venue, mid2: Option<i64>, lot: i64, usdc: f64) {
        if venue.position != self.last_pos {
            *self.time_at.entry(self.last_pos).or_default() += t - self.last_t;
            self.last_t = t;
            self.last_pos = venue.position;
            self.path.push((
                (t - self.start) as f64 * 1e-9,
                venue.position as f64 / lot as f64,
            ));
        }
        while t >= self.block_end {
            if let Some(w) = venue.wealth(mid2) {
                self.blocks.push((w - self.last_wealth) as f64 / usdc);
                self.last_wealth = w;
            } else {
                self.blocks.push(0.0);
            }
            self.block_end += self.block_ns;
        }
        while t >= self.hour_end {
            self.hourly
                .push(venue.wealth(mid2).map_or(f64::NAN, |w| w as f64 / usdc));
            self.hour_end += 3_600_000_000_000;
        }
    }
}

/// One fixed-spread baseline's own view (from delivered reports).
#[derive(Default)]
struct Fixed {
    /// Touch from the real-time book ticker (`fixed_spread_ticker`).
    ticker: bool,
    position: i64,
    /// side index 0 bid, 1 ask: (order id, price, live at venue as far as known, cancel sent)
    side: [Option<(u64, i64, bool)>; 2],
    next_id: u64,
}

enum Kind {
    Release(Box<ReleaseState>),
    Fixed(Fixed),
}
struct ReleaseState {
    engine: Engine,
    session: Session,
    _dir: tempdir::Dir,
    private_sequence: u64,
    facts_version: u64,
    stats: ReleaseRun,
    private_transport_ns: u64,
    diagnostic: Option<Diagnostic>,
    point: Option<Point>,
    diagnostic_horizon_ns: u64,
}
#[derive(Clone, Copy, PartialEq)]
enum PointOrder {
    Pending,
    Resting,
    Cancelling,
}
/// The point-estimate diagnostic strategy's own view of its orders.
struct Point {
    position: i64,
    /// Bid, ask: (order id, price atoms, state).
    side: [Option<(u64, i64, PointOrder)>; 2],
    next_id: u64,
    /// Order id -> (advantage Q̂ − Ŵ, side).
    advantage: BTreeMap<u64, (f64, i8)>,
    /// (due ns, side, fill price, lots atoms, advantage).
    markouts: Vec<(u64, i8, i64, i64, f64)>,
    /// (advantage, markout money at the horizon after the fill).
    realized: Vec<(f64, f64)>,
    posts: u64,
    cancels: u64,
    unsupported: u64,
    reviews: u64,
    /// Reviews where some post had Q̂ − Ŵ > 0, and the largest Q̂ − Ŵ and
    /// Q̂ − V̂ of any post seen.
    positive_reviews: u64,
    max_post_minus_w: f64,
    max_post_minus_v: f64,
    /// Q̂ − Ŵ of the best post per review (all reviews with a post).
    post_minus_w: Vec<f64>,
    /// Reviews where the best post also passes the gate's known bound.
    gate_would_admit: u64,
}
#[derive(Debug, Clone, Default, Serialize)]
pub struct PointReport {
    pub label: String,
    pub posts: u64,
    pub cancels: u64,
    pub unsupported: u64,
    pub reviews: u64,
    pub positive_reviews: u64,
    pub gate_would_admit: u64,
    pub max_post_minus_w: f64,
    pub max_post_minus_v: f64,
    /// Quantiles 1/5/50/95/99 % of the best post's Q̂ − Ŵ per review.
    pub post_minus_w_quantiles: Vec<f64>,
    /// Fills by advantage bin (USDC): count, mean horizon markout.
    pub by_advantage: Vec<serde_json::Value>,
}
/// One candidate simulated from one decision to the next.
struct Branch {
    side: i8,
    venue: Venue,
    q_hat: f64,
    opened_ns: u64,
}
/// State of the counterfactual diagnostic of one release run.
struct Diagnostic {
    queue: QueueBound,
    money: Money,
    options: Options,
    branches: Vec<Branch>,
    /// (receive ns at the next decision, residual money, side, seconds).
    residuals: Vec<(u64, f64, i8, f64)>,
    unsupported: u64,
    windows: Vec<Window>,
    done_windows: Vec<serde_json::Value>,
    last_window_ns: [u64; 2],
}
/// One post candidate followed over the value horizon.
struct Window {
    venue: Venue,
    row: serde_json::Value,
    opened_ns: u64,
    fill: Option<(u64, i64, i64)>,
}
#[derive(Debug, Clone, Default, Serialize)]
pub struct Counterfactual {
    pub residuals: usize,
    pub unsupported: u64,
    pub mean_residual_money: f64,
    pub mean_review_seconds: f64,
    pub mean_residual_by_side: BTreeMap<String, f64>,
    /// 97.5 % upper quantile of |block mean residual| (60 s blocks,
    /// circular block bootstrap), by block length.
    pub upper_abs_mean_by_block_length: BTreeMap<usize, f64>,
    /// horizon / mean review interval x the widest upper quantile: the
    /// residual of one review accumulated over the value horizon.
    pub bound_money: Option<f64>,
    pub horizon_seconds: f64,
    /// See `Options::counterfactual_window_every_ms`.
    pub windows: Vec<serde_json::Value>,
}
mod tempdir {
    pub struct Dir(pub std::path::PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

struct Run {
    name: String,
    venue: Venue,
    kind: Kind,
    tracker: Option<Tracker>,
    commands: BTreeMap<String, u64>,
}

const PRIVATE_SOURCE: &str = "private/sim-replay";

fn count(map: &mut BTreeMap<String, u64>, key: &str) {
    *map.entry(key.to_owned()).or_default() += 1;
}

impl ReleaseState {
    fn new(
        binding: Binding,
        config: Config,
        release: ModelRelease,
        dir: &std::path::Path,
    ) -> Result<Self> {
        std::fs::create_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let guard = tempdir::Dir(dir.to_path_buf());
        let mut engine = Engine::create(&dir.join("core.wal"), config, 1 << 26)?;
        engine.set_journal_maximum_bytes(u64::MAX / 4)?;
        engine.set_group_commit(Some(mm_core::journal::GroupCommit {
            maximum_records: 65536,
            maximum_bytes: 64 << 20,
            maximum_age: std::time::Duration::from_secs(3600),
        }))?;
        let mut session = Session::new(binding, &engine, Default::default())?;
        session.configure_model(&mut engine, release)?;
        Ok(Self {
            engine,
            session,
            _dir: guard,
            private_sequence: 0,
            facts_version: 0,
            stats: ReleaseRun::default(),
            private_transport_ns: 0,
            diagnostic: None,
            point: None,
            diagnostic_horizon_ns: 0,
        })
    }
    fn accounting(now: u64) -> TimeRange {
        let ms = now / 1_000_000;
        TimeRange {
            lower_ms: ms,
            upper_ms: ms,
        }
    }
    /// The private source, request counters and one complete
    /// reconciliation (an empty account), before the first decision.
    fn bootstrap(&mut self, now: u64) -> Result<()> {
        self.private_frame(now, vec![])?;
        let dims: Vec<(String, u64)> = self
            .engine
            .state()
            .config
            .requests
            .budget
            .limits
            .iter()
            .map(|(k, l)| (k.clone(), l.window_ms))
            .collect();
        let ms = now / 1_000_000;
        self.engine.apply(Event::RequestCounters {
            time: Self::accounting(now),
            counters: dims
                .into_iter()
                .map(|(d, w)| CounterSnapshot {
                    dimension: d,
                    window_start_ms: ms - ms % w.max(1),
                    used: 0,
                })
                .collect(),
        })?;
        let state = self.engine.state();
        let snapshot = mm_core::recovery::Snapshot {
            identity: state.config.contract.identity.clone(),
            started_ns: now,
            completed_ns: now,
            private_watermarks: BTreeMap::from([(PRIVATE_SOURCE.into(), self.private_sequence)]),
            complete_orders: true,
            complete_fills: true,
            complete_cash: true,
            position: 0,
            equivalent_cash: state.ledger.cash_product_atoms,
            equivalent_cash_tolerance: 0,
            money_decimals: state.config.contract.money_decimals,
            orders: vec![],
            evidence_hash: crate::hash(b"sim-replay: empty account at start"),
        };
        self.engine
            .apply(Event::Reconciliation(Box::new(snapshot)))?;
        Ok(())
    }
    fn private_frame(&mut self, now: u64, facts: Vec<Fact>) -> Result<u64> {
        self.private_sequence += 1;
        let frame = Frame {
            run_id: self.session.binding.deployment.clone(),
            identity: self.session.binding.contract.identity.clone(),
            source: PRIVATE_SOURCE.into(),
            sequence: self.private_sequence,
            receive_ns: now,
            wall_time_ns: now,
            exchange_time_ns: None,
            evidence_hash: crate::hash(
                format!("{PRIVATE_SOURCE}:{}:{now}", self.private_sequence).as_bytes(),
            ),
            facts,
            delivered: None,
            continuous: None,
        };
        let seq = self.session.canonical(&mut self.engine, frame, now)?;
        self.session
            .transport_at(&mut self.engine, true, now, now)?;
        Ok(seq)
    }
    fn health(&mut self, now: u64) -> Result<()> {
        let state = self.engine.state();
        let ttl = state.config.safety_policy.health_ttl_ms * 1_000_000;
        let mark = state
            .official_mark
            .as_ref()
            .ok_or("no mark for account health")?
            .price_atoms;
        let wealth = state
            .ledger
            .trading_wealth(mark, state.config.contract.money_decimals)?;
        let equity = wealth.max(0);
        self.facts_version += 1;
        let until = now + ttl;
        let health = AccountHealth {
            observed_ns: now,
            valid_until_ns: until,
            mark_price: mark,
            equity,
            free_margin: equity,
            position_equity: None,
            reconciled_position: state.ledger.position,
            facts_version: self.facts_version,
            public_valid_until_ns: until,
            private_valid_until_ns: until,
            strategy_valid_until_ns: until,
            transport_valid_until_ns: until,
            book_epoch: state.book.epoch,
            book_sequence: state.book.sequence,
        };
        self.engine.apply(Event::Health(health))?;
        Ok(())
    }
    fn next_id(&self) -> u64 {
        self.engine
            .state()
            .commands
            .keys()
            .next_back()
            .copied()
            .unwrap_or(0)
            + 1
    }
    /// Closes the branches opened at the previous decision against the
    /// state just decided, then opens one branch per post candidate.
    fn diagnose(&mut self, now: u64) {
        let Some(diag) = &mut self.diagnostic else {
            return;
        };
        let state = self.engine.state();
        let (Some(artifact), Some(last), Some(mark)) = (
            state.continuous.as_deref(),
            state.last_continuous.as_ref(),
            state.official_mark.as_ref(),
        ) else {
            return;
        };
        let units = state.config.contract.units();
        let (lot, tick) = (units.lot, units.tick);
        let usdc = 10f64.powi(i32::from(state.config.contract.money_decimals));
        let decision = &last.decision;
        let version = &artifact.value.model_version;
        // Receding horizon: every decision is valued at the release's fixed
        // value time, not at the kernel clock.
        let value_time = artifact
            .clock
            .as_ref()
            .map_or(decision.time, |c| c.decision_time);
        let Some(modes) = artifact
            .execution
            .as_ref()
            .and_then(|e| e.catalog.as_ref())
            .and_then(|c| c.modes(lot).ok())
        else {
            return;
        };
        let actual = &decision.state;
        for b in std::mem::take(&mut diag.branches) {
            let pending = !b.venue.arrivals.is_empty() || b.venue.reports.keys().any(|k| k.0 > now);
            let resting = b.venue.resting.first();
            let filled = b.venue.position / lot;
            let (inventory, side_state, edge) = if pending {
                let price_edge = resting.map(|r| {
                    let e = (mark.price_atoms - r.price) as f64 / tick as f64;
                    if b.side > 0 { e } else { -e }
                });
                (
                    0,
                    SideState::Order {
                        total_lots: 1,
                        filled_lots: 0,
                        pending: OrderPending::Place(mm_core::engine::CommandStatus::Attempted),
                    },
                    price_edge,
                )
            } else if let Some(r) = resting {
                let e = (mark.price_atoms - r.price) as f64 / tick as f64;
                (
                    0,
                    SideState::Order {
                        total_lots: 1,
                        filled_lots: 0,
                        pending: OrderPending::Resting,
                    },
                    Some(if b.side > 0 { e } else { -e }),
                )
            } else {
                (filled, SideState::Empty, None)
            };
            let base = &modes[actual.mode.min(modes.len() - 1)];
            let sides: Vec<(i8, SideState)> = base
                .sides
                .iter()
                .map(|(s, x)| (*s, if *s == b.side { side_state } else { *x }))
                .collect();
            let Some(mode) = modes.iter().position(|m| {
                m.inventory_lots == base.inventory_lots + inventory && m.sides == sides
            }) else {
                diag.unsupported += 1;
                continue;
            };
            let mut coordinates = actual.coordinates.clone();
            if let Some(e) = edge {
                coordinates[if b.side > 0 { 0 } else { 1 }] = e;
            }
            let reached = mm_core::joint::qvi::State { mode, coordinates };
            let Ok(v) = artifact.value.value(value_time, &reached, version) else {
                diag.unsupported += 1;
                continue;
            };
            let wealth = (b.venue.cash + diag.money.notional(mark.price_atoms, b.venue.position))
                as f64
                / usdc;
            diag.residuals.push((
                now,
                wealth + v - b.q_hat,
                b.side,
                (now - b.opened_ns) as f64 * 1e-9,
            ));
        }
        let Some(mode) = artifact.model.modes.get(actual.mode) else {
            return;
        };
        for intervention in mode
            .interventions
            .iter()
            .filter(|i| i.id.starts_with("post"))
        {
            let side = if intervention.id.contains("bid") {
                1i8
            } else {
                -1
            };
            let reset = &intervention.reset;
            let coordinates = actual
                .coordinates
                .iter()
                .zip(&reset.scale)
                .zip(&reset.shift)
                .map(|((x, a), b)| x * a + b)
                .collect();
            let destination = mm_core::joint::qvi::State {
                mode: reset.mode,
                coordinates,
            };
            let q_hat = match artifact.value.value(value_time, &destination, version) {
                Ok(v) => v,
                Err(e) => {
                    diag.unsupported += 1;
                    if diag.unsupported <= 3 {
                        eprintln!("counterfactual Q: {e} at {destination:?} time {value_time}");
                    }
                    continue;
                }
            };
            let touch = if side > 0 {
                state.book.bids.last_key_value()
            } else {
                state.book.asks.first_key_value()
            };
            let Some((&price, _)) = touch else { continue };
            let mut venue = Venue::new(diag.queue, diag.money, &diag.options);
            venue.log = None;
            venue.submit(
                now,
                Arrival::Post {
                    command_id: 1,
                    order_id: 1,
                    side,
                    price,
                    total: lot,
                },
            );
            let k = usize::from(side < 0);
            let every = diag.options.counterfactual_window_every_ms * 1_000_000;
            if every > 0 && now >= diag.last_window_ns[k] + every {
                diag.last_window_ns[k] = now;
                let level = |l: Option<(&i64, &i64)>| l.map(|(p, q)| (*p, *q));
                let (bid, ask) = (
                    level(state.book.bids.last_key_value()),
                    level(state.book.asks.first_key_value()),
                );
                diag.windows.push(Window {
                    venue: venue.clone_fresh(),
                    row: serde_json::json!({
                        "t_ns": now, "side": side, "q_hat": q_hat, "value": decision.value,
                        "coordinates": actual.coordinates, "mode": actual.mode,
                        "price": price, "mark0": mark.price_atoms,
                        "bid": bid, "ask": ask, "tick": tick, "lot": lot,
                    }),
                    opened_ns: now,
                    fill: None,
                });
            }
            diag.branches.push(Branch {
                side,
                venue,
                q_hat,
                opened_ns: now,
            });
        }
    }
    /// DIAGNOSTIC strategy (`Options::point_estimate_diagnostic`).
    fn point_decide(&mut self, now: u64, venue: &mut Venue) {
        let Some(p) = &mut self.point else {
            return;
        };
        let state = self.engine.state();
        let (Some(artifact), Some(last), Some(mark)) = (
            state.continuous.as_deref(),
            state.last_continuous.as_ref(),
            state.official_mark.as_ref(),
        ) else {
            return;
        };
        let units = state.config.contract.units();
        let (lot, tick) = (units.lot, units.tick);
        let usdc = 10f64.powi(i32::from(state.config.contract.money_decimals));
        // Markouts due: side x (mark - fill price) x quantity.
        let money = Money::of(&state.config.contract);
        let mut keep = Vec::new();
        for m in std::mem::take(&mut p.markouts) {
            if now >= m.0 {
                let pnl = i128::from(m.1) * money.notional(mark.price_atoms - m.2, m.3);
                p.realized.push((m.4, pnl as f64 / usdc));
            } else {
                keep.push(m);
            }
        }
        p.markouts = keep;
        let decision = &last.decision;
        let value_time = artifact
            .clock
            .as_ref()
            .map_or(decision.time, |c| c.decision_time);
        let version = &artifact.value.model_version;
        let Some(modes) = artifact
            .execution
            .as_ref()
            .and_then(|e| e.catalog.as_ref())
            .and_then(|c| c.modes(lot).ok())
        else {
            return;
        };
        // The strategy's own execution state, the kernel's coordinates.
        let mut coordinates = decision.state.coordinates.clone();
        let mut sides = Vec::new();
        for (k, side) in [(0usize, 1i8), (1, -1)] {
            let st = match p.side[k] {
                None => SideState::Empty,
                Some((_, price, o)) => {
                    let e = (mark.price_atoms - price) as f64 / tick as f64;
                    coordinates[k] = if side > 0 { e } else { -e };
                    SideState::Order {
                        total_lots: 1,
                        filled_lots: 0,
                        pending: match o {
                            PointOrder::Pending => {
                                OrderPending::Place(mm_core::engine::CommandStatus::Attempted)
                            }
                            PointOrder::Resting => OrderPending::Resting,
                            PointOrder::Cancelling => {
                                OrderPending::Cancel(mm_core::engine::CommandStatus::Attempted)
                            }
                        },
                    }
                }
            };
            sides.push((side, st));
        }
        let Some(mode) = modes
            .iter()
            .position(|m| m.inventory_lots == p.position / lot && m.sides == sides)
        else {
            p.unsupported += 1;
            return;
        };
        let own = mm_core::joint::qvi::State { mode, coordinates };
        let (Ok(v), Some(Ok(w))) = (
            artifact.value.value(value_time, &own, version),
            artifact
                .restricted_value
                .as_ref()
                .map(|r| r.value(value_time, &own, &r.model_version)),
        ) else {
            p.unsupported += 1;
            return;
        };
        let Some(spec) = artifact.model.modes.get(mode) else {
            return;
        };
        let tolerance = 1e-12 * (1.0 + v.abs());
        let mut best: Option<(f64, &str)> = None;
        p.reviews += 1;
        let mut best_post: Option<f64> = None;
        for i in &spec.interventions {
            let coordinates = own
                .coordinates
                .iter()
                .zip(&i.reset.scale)
                .zip(&i.reset.shift)
                .map(|((x, a), b)| x * a + b)
                .collect();
            let destination = mm_core::joint::qvi::State {
                mode: i.reset.mode,
                coordinates,
            };
            let Ok(q) = artifact.value.value(value_time, &destination, version) else {
                continue;
            };
            if i.id.starts_with("post") {
                best_post = Some(best_post.map_or(q, |b: f64| b.max(q)));
                p.max_post_minus_v = p.max_post_minus_v.max(q - v);
            }
            if q < v - tolerance || (i.id.starts_with("post") && q - w <= 0.0) {
                continue;
            }
            if best.is_none_or(|(b, _)| q > b) {
                best = Some((q, &i.id));
            }
        }
        if let Some(b) = best_post {
            p.post_minus_w.push(b - w);
            p.max_post_minus_w = p.max_post_minus_w.max(b - w);
            if b - w > 0.0 {
                p.positive_reviews += 1;
            }
            if decision.epsilon_a.is_some_and(|e| b - w - e > 0.0) {
                p.gate_would_admit += 1;
            }
        }
        let Some((q, id)) = best else { return };
        let side = if id.contains("bid") { 1i8 } else { -1 };
        let k = usize::from(side < 0);
        if id.starts_with("post") && p.side[k].is_none() {
            let touch = if side > 0 {
                state.book.bids.last_key_value()
            } else {
                state.book.asks.first_key_value()
            };
            let Some((&touch, _)) = touch else { return };
            let behind = id
                .rsplit_once("_behind")
                .and_then(|(_, b)| b.parse::<i64>().ok())
                .unwrap_or(0);
            let price = touch - i64::from(side) * behind * tick;
            p.next_id += 1;
            let order_id = p.next_id;
            venue.submit(
                now,
                Arrival::Post {
                    command_id: order_id,
                    order_id,
                    side,
                    price,
                    total: lot,
                },
            );
            p.side[k] = Some((order_id, price, PointOrder::Pending));
            p.advantage.insert(order_id, (q - w, side));
            p.posts += 1;
        } else if id.starts_with("cancel")
            && let Some((order_id, price, PointOrder::Resting)) = p.side[k]
        {
            venue.submit(
                now,
                Arrival::Cancel {
                    command_id: order_id,
                    order_id,
                },
            );
            p.side[k] = Some((order_id, price, PointOrder::Cancelling));
            p.cancels += 1;
        }
    }
    fn note_decision(&mut self) {
        if let Some(last) = &self.engine.state().last_continuous {
            match last.decision.epsilon_a {
                None => count(&mut self.stats.gate, "epsilon_unknown"),
                Some(e) => {
                    count(&mut self.stats.gate, "epsilon_known");
                    self.stats.epsilon_min = Some(self.stats.epsilon_min.map_or(e, |m| m.min(e)));
                    self.stats.epsilon_max = Some(self.stats.epsilon_max.map_or(e, |m| m.max(e)));
                }
            }
            let key = format!("{:?}", last.decision.choice);
            let key = key.split('(').next().unwrap_or("").to_owned()
                + match &last.decision.choice {
                    mm_core::joint::qvi::Choice::Intervene(id) => {
                        if id.starts_with("post") {
                            ":post"
                        } else if id.starts_with("cancel") {
                            ":cancel"
                        } else {
                            ":other"
                        }
                    }
                    _ => "",
                };
            count(&mut self.stats.choices, &key);
        }
    }
}

/// Run every scheduled task the engine has at `now` that the replay can
/// serve; submitted commands go to `venue`.
fn service(
    r: &mut ReleaseState,
    venue: &mut Venue,
    clock: &mut Clock,
    commands: &mut BTreeMap<String, u64>,
) -> Result<()> {
    let mut last_decide = false;
    for _ in 0..32 {
        let now = clock.now;
        if r.engine.state().recovery.is_none() {
            if r.engine.state().book.invalid.is_none() && r.engine.state().official_mark.is_some() {
                r.bootstrap(now)?;
            } else {
                return Ok(());
            }
        }
        let id = r.next_id();
        let safety = r
            .engine
            .state()
            .commands
            .keys()
            .copied()
            .find(|c| r.engine.state().safety_sendable(*c, now));
        let work = match safety {
            Some(command_id) => Work::Submit { command_id },
            None => match r.engine.next_work(now, id) {
                Ok(w) => w,
                Err(e) => {
                    count(&mut r.stats.refused, &format!("next_work: {e}"));
                    return Ok(());
                }
            },
        };
        let name = format!("{work:?}");
        count(
            &mut r.stats.work,
            name.split([' ', '{', '(']).next().unwrap_or(""),
        );
        match work {
            Work::Submit { command_id } => {
                let command =
                    match r
                        .engine
                        .take_command(command_id, now, ReleaseState::accounting(now))
                    {
                        Ok(c) => c,
                        Err(e) => {
                            count(&mut r.stats.refused, &format!("take_command: {e}"));
                            return Ok(());
                        }
                    };
                let lot = r.engine.state().config.contract.units().lot;
                let tick = r.engine.state().config.contract.units().tick;
                let arrival = match command.action {
                    Action::Post {
                        key,
                        side,
                        price,
                        lots,
                    } => Arrival::Post {
                        command_id,
                        order_id: key.id,
                        side,
                        price: price * tick,
                        total: lots * lot,
                    },
                    Action::Cancel { key } => Arrival::Cancel {
                        command_id,
                        order_id: key.id,
                    },
                    Action::Amend {
                        key,
                        price,
                        total_lots,
                        ..
                    } => Arrival::Amend {
                        command_id,
                        order_id: key.id,
                        price: price * tick,
                        total: total_lots * lot,
                    },
                    Action::Reduce { side, lots, limit } => Arrival::Reduce {
                        command_id,
                        side,
                        total: lots * lot,
                        limit: limit.map(|l| l * tick),
                    },
                };
                let kind = match &arrival {
                    Arrival::Post { .. } => "post",
                    Arrival::Cancel { .. } => "cancel",
                    Arrival::Amend { .. } => "amend",
                    Arrival::Reduce { .. } => "reduce",
                };
                count(commands, kind);
                venue.submit(now, arrival);
                clock.tick();
            }
            Work::RefreshHealth => {
                if r.engine
                    .state()
                    .commands
                    .values()
                    .any(|c| matches!(c.status, CommandStatus::Attempted | CommandStatus::Unknown))
                {
                    return Ok(());
                }
                if let Err(e) = r.health(now) {
                    count(&mut r.stats.refused, &format!("health: {e}"));
                    return Ok(());
                }
                clock.tick();
            }
            Work::RenewDeadman => {
                if let Err(e) = r.engine.apply(Event::DeadmanRequested { now_ns: now }) {
                    count(&mut r.stats.refused, &format!("deadman: {e}"));
                    return Ok(());
                }
                let generation = r
                    .engine
                    .state()
                    .safety
                    .renewal
                    .as_ref()
                    .map_or(0, |x| x.generation);
                let countdown_ms = r.engine.state().config.safety_policy.countdown_ms;
                r.engine.apply(Event::DeadmanConfirmed {
                    now_ns: now,
                    generation,
                    countdown_ms,
                })?;
                clock.tick();
            }
            Work::ExpireUnsent { at_ns } => {
                r.engine.apply(Event::ExpireUnsent { now_ns: at_ns })?;
            }
            Work::Withdraw { command_id } => {
                r.engine.apply(Event::WithdrawUnsent {
                    command_id,
                    now_ns: now,
                })?;
            }
            Work::Emergency { ref plan, ref exit } if !plan.commands.is_empty() => {
                r.engine.apply(Event::SafeExit {
                    exit: exit.clone(),
                    plan: plan.clone(),
                    now_ns: now,
                    expires_ns: now + 3_000_000_000,
                })?;
            }
            Work::FinishSession => {
                r.engine.apply(Event::CompleteSession)?;
            }
            Work::DecideContinuous { .. } => {
                if last_decide {
                    return Ok(());
                }
                last_decide = true;
                let before = r.engine.state().last_continuous.as_ref().map(|l| l.now_ns);
                r.session.tick_model(&mut r.engine, now)?;
                clock.tick();
                let after = r.engine.state().last_continuous.as_ref().map(|l| l.now_ns);
                if before != after {
                    r.stats.decisions += 1;
                    r.note_decision();
                    r.diagnose(now);
                    r.point_decide(now, venue);
                    if let Some(l) = &r.engine.state().last_continuous {
                        venue.record(format!(
                            "{} decide {:?} value {:e}",
                            l.now_ns, l.decision.choice, l.decision.value
                        ));
                    }
                }
            }
            _ => return Ok(()),
        }
    }
    Ok(())
}

/// The replay's strictly increasing clock (receive nanoseconds).
struct Clock {
    now: u64,
}
impl Clock {
    fn at(&mut self, t: u64) -> u64 {
        self.now = t.max(self.now + 1_000);
        self.now
    }
    fn tick(&mut self) {
        self.now += 1_000;
    }
}

/// Deliver the release's due reports through the session's canonical entry.
fn deliver_release(
    r: &mut ReleaseState,
    venue: &mut Venue,
    clock: &mut Clock,
    until: u64,
    commands: &mut BTreeMap<String, u64>,
) -> Result<()> {
    while let Some(t) = venue.next_event() {
        if t > until {
            break;
        }
        clock.at(t);
        let book = r.engine.state().book.clone();
        venue.arrive(t, &book);
        for (_, report) in venue.due(t) {
            let now = clock.at(t);
            if let Some(p) = &mut r.point {
                p.on_report(&report, now, &r.diagnostic_horizon_ns);
                continue;
            }
            let symbol = r.engine.state().config.contract.identity.instrument.clone();
            let fact = match report {
                Report::Fill {
                    order_id,
                    trade_id,
                    side,
                    quantity,
                    price,
                    fee,
                } => Fact::Fill {
                    order_id,
                    trade: mm_core::ledger::Trade {
                        symbol,
                        id: trade_id,
                        side: i64::from(side),
                        quantity,
                        price,
                        fee: Some(fee),
                        fee_residual: 0,
                    },
                },
                Report::Receipt(receipt) => Fact::Receipt(receipt),
            };
            if let Err(e) = r.private_frame(now, vec![fact]) {
                count(&mut r.stats.refused, &format!("private: {e}"));
            }
            clock.tick();
            let decided = r.engine.state().last_continuous.as_ref().map(|l| l.now_ns);
            service(r, venue, clock, commands)?;
            let _ = decided;
        }
    }
    Ok(())
}

fn deliver_fixed(f: &mut Fixed, venue: &mut Venue, book: &mm_core::facts::Book, until: u64) {
    while let Some(t) = venue.next_event() {
        if t > until {
            break;
        }
        venue.arrive(t, book);
        for (_, report) in venue.due(t) {
            match report {
                Report::Fill { side, quantity, .. } => f.position += i64::from(side) * quantity,
                Report::Receipt(receipt) => {
                    if receipt.terminal || !receipt.accepted {
                        for s in &mut f.side {
                            if s.is_some_and(|(id, _, _)| id == receipt.command_id) {
                                *s = None;
                            }
                        }
                    }
                }
            }
        }
    }
}

/// The fixed-spread rule: one order per side at the touch while the
/// inventory has room; an order no longer at the touch is cancelled.
/// Commands carry the order id as their id.
fn fixed_rule(
    f: &mut Fixed,
    venue: &mut Venue,
    book: &mm_core::facts::Book,
    ticker: Option<(i64, i64)>,
    now: u64,
    lots: i64,
    max_inventory: i64,
    commands: &mut BTreeMap<String, u64>,
) {
    if book.invalid.is_some() {
        return;
    }
    let (Some((&bid, _)), Some((&ask, _))) =
        (book.bids.last_key_value(), book.asks.first_key_value())
    else {
        return;
    };
    let (bid, ask) = if f.ticker {
        match ticker {
            Some(t) => t,
            None => return,
        }
    } else {
        (bid, ask)
    };
    // Fills not yet reported cannot be known; the venue's resting set is not read.
    for (i, side) in [(0usize, 1i8), (1, -1)] {
        let touch = if side > 0 { bid } else { ask };
        match f.side[i] {
            None => {
                let after = f.position + i64::from(side) * lots;
                if after.abs() <= max_inventory {
                    f.next_id += 1;
                    let id = f.next_id;
                    venue.submit(
                        now,
                        Arrival::Post {
                            command_id: id,
                            order_id: id,
                            side,
                            price: touch,
                            total: lots,
                        },
                    );
                    count(commands, "post");
                    f.side[i] = Some((id, touch, false));
                }
            }
            Some((id, price, false)) if price != touch => {
                venue.submit(
                    now,
                    Arrival::Cancel {
                        command_id: id,
                        order_id: id,
                    },
                );
                count(commands, "cancel");
                f.side[i] = Some((id, price, true));
            }
            _ => {}
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Paired {
    pub a: String,
    pub b: String,
    pub queue: QueueBound,
    pub blocks: usize,
    pub per_hour_usdc: f64,
    /// Widest 95 % circular block bootstrap interval of the per-hour
    /// difference over the block lengths.
    pub per_hour_95: Option<(f64, f64)>,
    pub by_block_length: BTreeMap<usize, Option<(f64, f64)>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Report_ {
    pub options: Options,
    pub release_artifact_hash: Option<String>,
    pub seconds_replayed: f64,
    pub public_records: u64,
    pub runs: Vec<RunReport>,
    pub paired: Vec<Paired>,
    pub reader: crate::binance_recording::ReaderReport,
    pub market_refused: BTreeMap<String, u64>,
    pub assumptions: Vec<String>,
    /// FINAL_SYSTEM_DESIGN 2.3: a recording replayed with another
    /// strategy's commands; its queue positions and fills are
    /// counterfactual estimates, not the recorded run's.
    pub mode: String,
}
pub type SimReport = Report_;

/// The whole replay: the release (if given) and the fixed-spread baseline
/// under each queue bound, the no-trade baseline, on one pass over the
/// recording.
#[allow(clippy::too_many_arguments)]
pub fn run(
    binding: Binding,
    mut config: Config,
    release: Option<ModelRelease>,
    gate: Option<mm_core::joint::adverse_selection::GateTable>,
    options: Options,
    public: impl std::io::BufRead,
    market: impl std::io::BufRead,
    symbol: &str,
    scratch: &std::path::Path,
) -> Result<SimReport> {
    options.validate()?;
    let mut binding = binding;
    if let Some(r) = &release {
        config.contract = r
            .program
            .contract
            .clone()
            .ok_or("release program without a contract")?;
        binding.contract = config.contract.clone();
    }
    if let Some(g) = gate {
        config.fee_gate.adverse_selection = Some(g);
    }
    let money = Money::of(&config.contract);
    let units = config.contract.units().clone();
    let lot = units.lot;
    let usdc = 10f64.powi(i32::from(config.contract.money_decimals));
    std::fs::create_dir(scratch).map_err(|e| format!("{}: {e}", scratch.display()))?;
    let _scratch = tempdir::Dir(scratch.to_path_buf());
    // The market session: the production book every baseline reads.
    let mut market_engine = Engine::create(&scratch.join("market.wal"), config.clone(), 1 << 26)?;
    market_engine.set_journal_maximum_bytes(u64::MAX / 4)?;
    market_engine.set_group_commit(Some(mm_core::journal::GroupCommit {
        maximum_records: 65536,
        maximum_bytes: 64 << 20,
        maximum_age: std::time::Duration::from_secs(3600),
    }))?;
    let mut market_session = Session::new(binding.clone(), &market_engine, Default::default())?;
    let mut runs: Vec<Run> = vec![];
    for (i, &queue) in options.queues.iter().enumerate() {
        if let Some(r) = &release {
            let variants = std::iter::once(("release", None))
                .filter(|_| !options.point_estimate_only)
                .chain(
                    options
                        .release_recovery
                        .clone()
                        .map(|c| ("release_with_recovery", Some(c))),
                );
            let variants = variants.chain(options.point_estimate_diagnostic.then(|| {
                (
                    "release_point_estimate",
                    options.point_estimate_recovery.clone(),
                )
            }));
            for (j, (name, recovery)) in variants.enumerate() {
                let mut r = r.clone();
                if recovery.is_some() {
                    r.recovery = recovery.clone();
                }
                let mut state = ReleaseState::new(
                    binding.clone(),
                    config.clone(),
                    r,
                    &scratch.join(format!("release-{i}-{j}")),
                )?;
                state.stats.recovery = recovery;
                state.diagnostic_horizon_ns = (options.counterfactual_horizon_seconds * 1e9) as u64;
                if name == "release_point_estimate" {
                    state.point = Some(Point::default());
                }
                if options.counterfactual_diagnostic {
                    state.diagnostic = Some(Diagnostic {
                        queue,
                        money,
                        options: options.clone(),
                        branches: vec![],
                        residuals: vec![],
                        unsupported: 0,
                        windows: vec![],
                        done_windows: vec![],
                        last_window_ns: [0, 0],
                    });
                }
                runs.push(Run {
                    name: name.into(),
                    venue: Venue::new(queue, money, &options),
                    kind: Kind::Release(Box::new(state)),
                    tracker: None,
                    commands: BTreeMap::new(),
                });
            }
        }
        runs.push(Run {
            name: "fixed_spread".into(),
            venue: Venue::new(queue, money, &options),
            kind: Kind::Fixed(Fixed::default()),
            tracker: None,
            commands: BTreeMap::new(),
        });
        if options.fixed_ticker {
            runs.push(Run {
                name: "fixed_spread_ticker".into(),
                venue: Venue::new(queue, money, &options),
                kind: Kind::Fixed(Fixed {
                    ticker: true,
                    ..Fixed::default()
                }),
                tracker: None,
                commands: BTreeMap::new(),
            });
        }
    }
    let fixed_lots = options.fixed_lots * lot;
    let fixed_max = options.fixed_maximum_inventory_lots * lot;
    let mut reader = Reader::new(public, market, symbol);
    if let Some(lag) = options.market_retime_lag_ms {
        reader = reader.with_market_retime((lag * 1e6).round() as u64);
    }
    let mut clocks: Vec<Clock> = runs.iter().map(|_| Clock { now: 0 }).collect();
    let mut market_refused = BTreeMap::new();
    let mut last_valid_book: Option<mm_core::facts::Book> = None;
    let mut last_trade = 0u64;
    let mut start = None;
    let mut last_t = 0u64;
    let mut public_records = 0u64;
    loop {
        let invalid = market_engine.state().book.invalid.is_some();
        let Some(record) = reader.next(invalid)? else {
            break;
        };
        match record {
            Record::Public {
                raw, receive_ns, ..
            } => {
                public_records += 1;
                let t = receive_ns;
                last_t = t;
                let start_t = *start.get_or_insert(t);
                // The production book for the baselines.
                if let Err(e) = market_session.public_at(&mut market_engine, &raw, t, t) {
                    count(&mut market_refused, &e);
                }
                let book = market_engine.state().book.clone();
                // The latest book ticker, unless older than a second.
                let ticker = market_engine
                    .state()
                    .last_ticker
                    .as_ref()
                    .filter(|k| t.saturating_sub(k.receive_ns) <= 1_000_000_000)
                    .map(|k| (k.bid, k.ask));
                if book.invalid.is_none() && book.coverage.is_some() {
                    last_valid_book = Some(book.clone());
                }
                // A new public trade (one aggregate trade per frame).
                let trade = market_engine
                    .state()
                    .last_public_trade
                    .clone()
                    .filter(|p| p.trade_id > last_trade);
                let trade = trade.map(|p| {
                    last_trade = p.trade_id;
                    let quantity = binance_protocol::AggTrade::parse(&raw)
                        .ok()
                        .and_then(|a| a.normal_quantity)
                        .map(|n| {
                            let d = i32::from(units.quantity_decimals) - i32::from(n.scale);
                            if d >= 0 {
                                n.atoms * 10i128.pow(d as u32)
                            } else {
                                n.atoms / 10i128.pow((-d) as u32)
                            }
                        })
                        .and_then(|q| i64::try_from(q).ok())
                        .unwrap_or(p.quantity);
                    (if p.side > 0 { 1i8 } else { -1 }, p.price, quantity)
                });
                for (run, clock) in runs.iter_mut().zip(clocks.iter_mut()) {
                    let tracker = run
                        .tracker
                        .get_or_insert_with(|| Tracker::new(start_t, options.block_ms * 1_000_000));
                    match &mut run.kind {
                        Kind::Release(r) => {
                            deliver_release(
                                r,
                                &mut run.venue,
                                clock,
                                t.saturating_sub(1),
                                &mut run.commands,
                            )?;
                            let now = clock.at(t);
                            // The private connection's keepalive (the
                            // service's user-data stream stays open).
                            if now >= r.private_transport_ns + 1_000_000_000 {
                                r.session.transport_at(&mut r.engine, true, now, now)?;
                                r.private_transport_ns = now;
                            }
                            service(r, &mut run.venue, clock, &mut run.commands)?;
                            let now = clock.at(now);
                            let before =
                                r.engine.state().last_continuous.as_ref().map(|l| l.now_ns);
                            if let Err(e) = r.session.public_at(&mut r.engine, &raw, now, now) {
                                count(&mut r.stats.refused, &format!("public: {e}"));
                            }
                            let after = r.engine.state().last_continuous.as_ref().map(|l| l.now_ns);
                            if before != after {
                                r.stats.decisions += 1;
                                r.note_decision();
                                r.diagnose(now);
                                r.point_decide(now, &mut run.venue);
                                if let Some(l) = &r.engine.state().last_continuous {
                                    run.venue.record(format!(
                                        "{} decide {:?} value {:e}",
                                        l.now_ns, l.decision.choice, l.decision.value
                                    ));
                                }
                            }
                            if r.stats.fault_after_s.is_none()
                                && r.engine.state().model_fault.is_some()
                            {
                                r.stats.fault_after_s = Some((now - start_t) as f64 * 1e-9);
                            }
                            let own_book = r.engine.state().book.clone();
                            if let Some((taker, price, q)) = trade {
                                run.venue.trade(now, taker, price, q);
                            }
                            run.venue.cross(now, &own_book);
                            if let Some(diag) = &mut r.diagnostic {
                                let mark = r
                                    .engine
                                    .state()
                                    .official_mark
                                    .as_ref()
                                    .map(|m| m.price_atoms);
                                let horizon =
                                    (diag.options.counterfactual_horizon_seconds * 1e9) as u64;
                                let usdc = 10f64.powi(i32::from(
                                    r.engine.state().config.contract.money_decimals,
                                ));
                                let mut open = Vec::new();
                                for mut w in std::mem::take(&mut diag.windows) {
                                    w.venue.arrive(now, &own_book);
                                    if let Some((taker, price, q)) = trade {
                                        w.venue.trade(now, taker, price, q);
                                    }
                                    w.venue.cross(now, &own_book);
                                    if w.fill.is_none() && w.venue.position != 0 {
                                        w.fill = Some((
                                            now,
                                            mark.unwrap_or(0),
                                            mid2(&own_book).unwrap_or(0),
                                        ));
                                    }
                                    if now >= w.opened_ns + horizon {
                                        let m = mark.unwrap_or(0);
                                        let row = w.row.as_object_mut().unwrap();
                                        row.insert("t1_ns".into(), now.into());
                                        row.insert("mark1".into(), m.into());
                                        row.insert("mid2_1".into(), mid2(&own_book).into());
                                        row.insert("position".into(), w.venue.position.into());
                                        row.insert(
                                            "arrived".into(),
                                            w.venue.arrivals.is_empty().into(),
                                        );
                                        row.insert(
                                            "rejected".into(),
                                            (w.venue.rejected_posts > 0).into(),
                                        );
                                        row.insert(
                                            "resting".into(),
                                            (!w.venue.resting.is_empty()).into(),
                                        );
                                        row.insert("fill".into(), serde_json::json!(w.fill.map(|(t, m, mid)| serde_json::json!({"t_ns": t, "mark": m, "mid2": mid}))));
                                        row.insert(
                                            "wealth_marked_usdc".into(),
                                            ((w.venue.cash
                                                + diag.money.notional(m, w.venue.position))
                                                as f64
                                                / usdc)
                                                .into(),
                                        );
                                        diag.done_windows.push(w.row);
                                    } else {
                                        open.push(w);
                                    }
                                }
                                diag.windows = open;
                                for b in &mut diag.branches {
                                    b.venue.arrive(now, &own_book);
                                    if let Some((taker, price, q)) = trade {
                                        b.venue.trade(now, taker, price, q);
                                    }
                                    b.venue.cross(now, &own_book);
                                }
                            }
                            clock.tick();
                            service(r, &mut run.venue, clock, &mut run.commands)?;
                            tracker.observe(t, &run.venue, mid2(&own_book), lot, usdc);
                        }
                        Kind::Fixed(f) => {
                            deliver_fixed(f, &mut run.venue, &book, t.saturating_sub(1));
                            if let Some((taker, price, q)) = trade {
                                run.venue.trade(t, taker, price, q);
                            }
                            run.venue.cross(t, &book);
                            fixed_rule(
                                f,
                                &mut run.venue,
                                &book,
                                ticker,
                                t,
                                fixed_lots,
                                fixed_max,
                                &mut run.commands,
                            );
                            tracker.observe(t, &run.venue, mid2(&book), lot, usdc);
                        }
                    }
                }
            }
            Record::Disconnect { .. } => {
                market_session.disconnect(&mut market_engine, false)?;
                for run in &mut runs {
                    if let Kind::Release(r) = &mut run.kind {
                        r.session.disconnect(&mut r.engine, false)?;
                    }
                }
            }
            Record::MarketGap { reason, .. } => {
                count(&mut market_refused, &format!("market_gap_{reason}"))
            }
        }
    }
    let start = start.ok_or("empty recording")?;
    let close_book = last_valid_book.ok_or("no valid book in the recording")?;
    let mut reports = vec![];
    for run in &mut runs {
        // Reports still in flight reach the venue's account already; the
        // position is the venue's.
        let tracker = run
            .tracker
            .get_or_insert_with(|| Tracker::new(start, options.block_ms * 1_000_000));
        let m2 = mid2(&close_book);
        tracker.observe(last_t, &run.venue, m2, lot, usdc);
        *tracker.time_at.entry(tracker.last_pos).or_default() += last_t - tracker.last_t;
        let before = run.venue.wealth(m2).unwrap_or(0);
        let (close, covered) = liquidation(
            &close_book,
            money,
            run.venue.position,
            options.taker_fee_millibp,
        );
        let marked_close = close + money.notional(m2.unwrap_or(0), run.venue.position) / -2;
        let net = run.venue.cash + close;
        let mut blocks = tracker.blocks.clone();
        let tail = (before - tracker.last_wealth) as f64 / usdc + marked_close as f64 / usdc;
        if let Some(b) = blocks.last_mut() {
            *b += tail;
        } else {
            blocks.push(tail);
        }
        let total: u64 = tracker.time_at.values().sum();
        let release = match &mut run.kind {
            Kind::Release(r) => {
                let state = r.engine.state();
                let mut stats = r.stats.clone();
                stats.engine_wealth_usdc = state.official_mark.as_ref().and_then(|m| {
                    state
                        .ledger
                        .trading_wealth(m.price_atoms, state.config.contract.money_decimals)
                        .ok()
                        .map(|w| (w - state.config.initial_cash) as f64 / usdc)
                });
                stats.engine_position_lots = state.ledger.position as f64 / lot as f64;
                stats.halts = state.halted.iter().cloned().collect();
                stats.model_fault = state.model_fault.clone();
                stats.model_outages = state.model_outages;
                stats.point_estimate = r.point.as_ref().map(Point::report);
                if let Some(diag) = &r.diagnostic {
                    let horizon = options.counterfactual_horizon_seconds;
                    stats.counterfactual =
                        Some(counterfactual_summary(diag, start, &options, horizon));
                }
                Some(stats)
            }
            Kind::Fixed(_) => None,
        };
        reports.push(RunReport {
            strategy: run.name.clone(),
            queue: run.venue.queue,
            net_usdc: net as f64 / usdc,
            net_before_close_usdc: before as f64 / usdc,
            close_usdc: marked_close as f64 / usdc,
            close_covered: covered,
            fees_usdc: run.venue.fees as f64 / usdc,
            maker_fills: run.venue.maker_fills,
            taker_fills: run.venue.taker_fills,
            volume_lots: run.venue.volume as f64 / lot as f64,
            rejected_posts: run.venue.rejected_posts,
            final_position_lots: run.venue.position as f64 / lot as f64,
            inventory_time_share: tracker
                .time_at
                .iter()
                .map(|(k, v)| ((k / lot).to_string(), *v as f64 / total.max(1) as f64))
                .collect(),
            inventory_path: tracker.path.clone(),
            hourly_wealth_usdc: tracker.hourly.clone(),
            blocks,
            commands: run.commands.clone(),
            release,
            events: run.venue.events,
            event_digest: mm_core::journal::hex(&<[u8; 32]>::from(
                run.venue.digest.clone().finalize(),
            )),
            events_log: run.venue.log.take().unwrap_or_default(),
        });
    }
    // No trade: zero in every block, by construction.
    let nblocks = reports.iter().map(|r| r.blocks.len()).max().unwrap_or(0);
    for &queue in &options.queues {
        reports.push(RunReport {
            strategy: "no_trade".into(),
            queue,
            blocks: vec![0.0; nblocks],
            close_covered: true,
            ..Default::default()
        });
    }
    let blocks_per_hour = 3_600_000.0 / options.block_ms as f64;
    let mut paired = vec![];
    for &queue in &options.queues {
        let find = |s: &str| reports.iter().find(|r| r.strategy == s && r.queue == queue);
        let pairs = [
            ("release", "no_trade"),
            ("release_point_estimate", "no_trade"),
            ("release_point_estimate", "fixed_spread"),
            ("release", "fixed_spread"),
            ("release_with_recovery", "no_trade"),
            ("release_with_recovery", "fixed_spread"),
            ("fixed_spread", "no_trade"),
            ("fixed_spread_ticker", "no_trade"),
            ("fixed_spread_ticker", "fixed_spread"),
        ];
        for (a, b) in pairs {
            let (Some(ra), Some(rb)) = (find(a), find(b)) else {
                continue;
            };
            let n = ra.blocks.len().min(rb.blocks.len());
            let diff: Vec<f64> = (0..n).map(|i| ra.blocks[i] - rb.blocks[i]).collect();
            let mean = diff.iter().sum::<f64>() / n.max(1) as f64;
            let mut by = BTreeMap::new();
            let mut widest: Option<(f64, f64)> = None;
            for &l in &options.bootstrap_block_lengths {
                let ci = crate::passive_replay::circular_block_bootstrap_95(
                    &diff,
                    l,
                    options.bootstrap,
                    options.seed,
                )
                .map(|(lo, hi)| (lo * blocks_per_hour, hi * blocks_per_hour));
                if let Some((lo, hi)) = ci {
                    widest = Some(match widest {
                        Some((a, b)) if b - a >= hi - lo => (a, b),
                        _ => (lo, hi),
                    });
                }
                by.insert(l, ci);
            }
            paired.push(Paired {
                a: a.into(),
                b: b.into(),
                queue,
                blocks: n,
                per_hour_usdc: mean * blocks_per_hour,
                per_hour_95: widest,
                by_block_length: by,
            });
        }
    }
    Ok(Report_ {
        options,
        release_artifact_hash: release.as_ref().map(|r| r.artifact_hash.clone()),
        seconds_replayed: (last_t - start) as f64 * 1e-9,
        public_records,
        runs: reports,
        paired,
        reader: reader.report.clone(),
        market_refused,
        mode: "counterfactual: recorded public messages, simulated own execution; queue and fills are estimates".into(),
        assumptions: vec![
            "hypothetical own orders: no market impact; queue position bracketed by front/back".into(),
            "account health is supplied by the replay (equity = engine ledger wealth at the mark) whenever the scheduler asks and no command is in flight; deadman renewals are confirmed at once; one complete reconciliation of an empty account at the start".into(),
            "fees: maker and taker rates are inputs, not account rates".into(),
            "the closing sweep takes the last valid book at the end with the taker fee".into(),
            "public data cannot identify own queue position, cancel races or actual fees; a restricted live experiment is needed (FINAL_SYSTEM_DESIGN 16.4)".into(),
        ],
    })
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
            log_events: false,
            counterfactual_diagnostic: false,
            counterfactual_horizon_seconds: 0.0,
            counterfactual_window_every_ms: 0,
            point_estimate_diagnostic: false,
            point_estimate_recovery: None,
            point_estimate_only: false,
            fixed_ticker: false,
            market_retime_lag_ms: None,
        }
    }
    fn venue(queue: QueueBound) -> Venue {
        Venue::new(queue, Money { num: 1, den: 1 }, &options())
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
        );
        v.arrive(MS, b);
    }

    // Front fills on the first touching trade; back waits for the visible
    // 500 ahead; a trade through the price fills whole either way.
    #[test]
    fn the_queue_bounds_bracket_the_fill() {
        let b = book();
        let (mut front, mut back) = (venue(QueueBound::Front), venue(QueueBound::Back));
        for v in [&mut front, &mut back] {
            post(v, &b, 1, 9_900);
            v.trade(2 * MS, -1, 9_900, 300);
        }
        assert_eq!(front.position, 2);
        assert_eq!(back.position, 0);
        back.trade(3 * MS, -1, 9_900, 201);
        assert_eq!(back.position, 1, "200 left ahead, 1 of 201 reaches us");
        back.trade(4 * MS, -1, 9_800, 1);
        assert_eq!(back.position, 2, "a trade through fills the rest");
        assert_eq!(back.cash, -2 * 9_900);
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
        );
        v.trade(MS + MS / 2, 1, 10_000, 5);
        v.arrive(3 * MS, &b);
        assert_eq!(v.position, -2);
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
        let (cash, covered) = liquidation(&book(), Money { num: 1, den: 1 }, 2, 4000);
        assert!(covered);
        // 2 x 9900 received, fee ceil(19800 * 4000 / 1e7) = 8.
        assert_eq!(cash, 19_800 - 8);
    }
}
