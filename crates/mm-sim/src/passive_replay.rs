//! Offline replay of a `tools/market-census/record_l2.py` recording with
//! hypothetical passive orders (audits C3 and A7). Never
//! connects, authenticates or sends.
//!
//! The hypothetical queue estimate follows the deliberately unfavourable
//! assumptions used by `tools/market-census/l2book.py`:
//!
//! - Our order is hypothetical: it is not in the feed and changes nobody's
//!   behaviour (no queue position of ours, no market impact). Every result
//!   built on it is therefore an upper bound of what a real order could do.
//! - At placement everything visible at our price is ahead of us.
//! - The quantity ahead shrinks only through trades at our price on our
//!   side and through level decreases not explained by a trade within
//!   `match_ms` of receive time; those cancellations are charged to the
//!   queue behind us first.
//! - We are filled only by trade evidence: a trade at our price beyond the
//!   quantity ahead fills us (up to our size), a trade through our price
//!   fills us completely. Only book trades (`fill`, `liquidation`) executed
//!   after we joined count; trades first seen in a `trade_snapshot` are
//!   skipped.
//!
//! In addition (not in `l2book.py`): an order becomes live only
//! `latency_ms` of exchange time after the decision (a post that would then
//! cross the book is refused, as post-only), and a cancel takes effect only
//! `latency_ms` after it is decided (the order can still fill meanwhile).
//!
//! The clock is the exchange time of the symbol's book deltas and trades,
//! made monotonic (the running maximum). Mid prices are the touch mid of a
//! valid book; a horizon that ends while the book is invalid, or after the
//! recording, drops its sample (counted).
use exchange_connectors::Result;
use mm_core::Units;
use mm_core::joint::adverse_selection::{Bins, CellKey, Sample};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};

/// One replay event of the chosen symbol.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Snapshot,
    /// side (1 bid, -1 ask), price ticks, new quantity, old quantity.
    Delta(i8, i64, f64, f64),
    Trade {
        price: i64,
        qty: f64,
        /// Taker side: 1 buy, -1 sell.
        taker: i8,
        book_trade: bool,
        snapshot: bool,
    },
    /// Official mark price (ticker `markPrice`), in ticks (not rounded).
    Mark(f64),
    /// The book is unknown until the next snapshot.
    Invalid,
    /// The recorder stopped.
    End,
}
#[derive(Debug, Clone)]
pub struct Stamped {
    /// Exchange time, ms (running maximum).
    pub t: u64,
    /// Local receive (wall) time, ms.
    pub rx: u64,
    pub event: Event,
}

/// Price-level book in integer ticks (best bid = last bid key).
#[derive(Debug, Default, Clone)]
pub struct Book {
    pub bids: BTreeMap<i64, f64>,
    pub asks: BTreeMap<i64, f64>,
}
impl Book {
    fn set(&mut self, side: i8, price: i64, qty: f64) -> f64 {
        let map = if side > 0 {
            &mut self.bids
        } else {
            &mut self.asks
        };
        let old = map.get(&price).copied().unwrap_or(0.0);
        if qty <= 0.0 {
            map.remove(&price);
        } else {
            map.insert(price, qty);
        }
        old
    }
    pub fn best_bid(&self) -> Option<(i64, f64)> {
        self.bids.last_key_value().map(|(p, q)| (*p, *q))
    }
    pub fn best_ask(&self) -> Option<(i64, f64)> {
        self.asks.first_key_value().map(|(p, q)| (*p, *q))
    }
    pub fn quantity(&self, side: i8, price: i64) -> f64 {
        let map = if side > 0 { &self.bids } else { &self.asks };
        map.get(&price).copied().unwrap_or(0.0)
    }
    /// Touch mid in ticks; `None` on a one-sided or crossed book.
    pub fn mid(&self) -> Option<f64> {
        let (b, _) = self.best_bid()?;
        let (a, _) = self.best_ask()?;
        (a > b).then_some((a + b) as f64 / 2.0)
    }
}

/// A replayed event stream with the book it maintains: a recording
pub trait Feed {
    /// Events of the next input unit (a recording line or record); `None`
    /// at the end. The book already reflects them.
    fn next_events(&mut self) -> Result<Option<Vec<Stamped>>>;
    fn book(&self) -> &Book;
    fn valid(&self) -> bool;
    fn stats(&self) -> BTreeMap<String, u64>;
}

/// A Binance USD-M recording (`bn` and `bnm` files, see
/// [`exchange_connectors::binance_recording`]) through the production decoder
/// ([`exchange_connectors::market::MarketAdapter`]: `lastUpdateId`/`U`/`u`/`pu`
/// continuity, canonical `mm_core::facts::Book`). The replay book is a
/// copy of the canonical one in ticks (prices) and base units
/// (quantities), updated from the decoded facts only; every snapshot
/// replaces it with the canonical book.
///
/// Event clock: the venue's transaction time `T` of depth updates and
/// aggregate trades, made monotonic (running maximum); snapshots retain the
/// current event clock because REST snapshots have no transaction time; mark
/// prices take the clock as it stands. Aggregate trades fill and advance
/// queues by their non-RPI quantity `nq` (RPI orders are not in the
/// visible book; the conservative choice), the total `q` when absent.
pub struct BinanceFeed<P, M> {
    reader: exchange_connectors::binance_recording::Reader<P, M>,
    adapter: exchange_connectors::market::MarketAdapter,
    book: Book,
    units: Units,
    clock: u64,
    /// Exchange time the book became unknown (for `invalid_ms`).
    invalid_since: Option<u64>,
    stats: BTreeMap<String, u64>,
}
impl<P: std::io::BufRead, M: std::io::BufRead> BinanceFeed<P, M> {
    pub fn new(public: P, market: M, symbol: &str, units: Units) -> Result<Self> {
        units.validate()?;
        let adapter = exchange_connectors::market::MarketAdapter::new(
            exchange_connectors::Venue::Binance,
            exchange_connectors::binance_recording::identity(symbol),
            units,
            1_000_000,
        )?;
        Ok(Self {
            reader: exchange_connectors::binance_recording::Reader::new(public, market, symbol),
            adapter,
            book: Book::default(),
            units,
            clock: 0,
            invalid_since: None,
            stats: BTreeMap::new(),
        })
    }
    /// The canonical book the decoder holds.
    pub fn canonical(&self) -> &mm_core::facts::Book {
        self.adapter.book()
    }
    fn count(&mut self, key: &str) {
        *self.stats.entry(key.into()).or_default() += 1;
    }
    /// Book state bookkeeping: exchange ms spent without a valid book
    /// (`invalid_ms`), from the first invalidation to the next snapshot.
    fn note_validity(&mut self, events: &[Stamped]) {
        for e in events {
            match e.event {
                Event::Invalid => {
                    self.invalid_since.get_or_insert(e.t);
                }
                Event::Snapshot => {
                    if let Some(since) = self.invalid_since.take() {
                        *self.stats.entry("invalid_ms".into()).or_default() +=
                            e.t.saturating_sub(since);
                    }
                }
                _ => {}
            }
        }
    }
    fn ticks(&self, atoms: i64) -> i64 {
        atoms / self.units.tick
    }
    fn quantity(&self, atoms: i64) -> f64 {
        atoms as f64 / 10f64.powi(i32::from(self.units.quantity_decimals))
    }
    fn mirror(&mut self) {
        let canonical = self.adapter.book();
        let mut book = Book::default();
        for (p, q) in canonical.bids.iter() {
            book.bids.insert(self.ticks(*p), self.quantity(*q));
        }
        for (p, q) in canonical.asks.iter() {
            book.asks.insert(self.ticks(*p), self.quantity(*q));
        }
        self.book = book;
    }
}
impl<P: std::io::BufRead, M: std::io::BufRead> Feed for BinanceFeed<P, M> {
    fn next_events(&mut self) -> Result<Option<Vec<Stamped>>> {
        let events = self.next_raw()?;
        if let Some(e) = &events {
            self.note_validity(e);
        }
        Ok(events)
    }
    fn book(&self) -> &Book {
        &self.book
    }
    fn valid(&self) -> bool {
        let b = self.adapter.book();
        b.invalid.is_none() && b.coverage.is_some()
    }
    fn stats(&self) -> BTreeMap<String, u64> {
        let mut stats = self.stats.clone();
        if let Some(since) = self.invalid_since {
            *stats.entry("invalid_ms".into()).or_default() += self.clock.saturating_sub(since);
        }
        stats
    }
}
impl<P: std::io::BufRead, M: std::io::BufRead> BinanceFeed<P, M> {
    fn next_raw(&mut self) -> Result<Option<Vec<Stamped>>> {
        use exchange_connectors::binance_recording::Record;
        let invalid = self.adapter.book().invalid.is_some();
        let Some(record) = self.reader.next(invalid)? else {
            for (k, v) in &self.reader.report.lines {
                self.stats.insert(k.clone(), *v);
            }
            for (k, v) in &self.reader.report.markers {
                self.stats.insert(format!("marker_{k}"), *v);
            }
            let r = self.reader.report.clone();
            self.stats.insert("snapshots_used".into(), r.snapshots_used);
            self.stats.insert(
                "snapshots_unused_while_valid".into(),
                r.snapshots_unused_while_valid,
            );
            self.stats
                .insert("frames_held_dropped".into(), r.frames_held_dropped);
            return Ok(None);
        };
        let t = self.clock;
        match record {
            Record::Disconnect { receive_ns } => {
                self.adapter.disconnect();
                self.count("disconnects");
                Ok(Some(vec![Stamped {
                    t,
                    rx: receive_ns / 1_000_000,
                    event: Event::Invalid,
                }]))
            }
            Record::MarketGap { receive_ns, reason } => {
                // Trades were missed: every live estimate stops (Invalid);
                // the book itself is still known (Snapshot re-arms).
                self.count(&format!("market_gap_{reason}"));
                let rx = receive_ns / 1_000_000;
                let mut out = vec![Stamped {
                    t,
                    rx,
                    event: Event::Invalid,
                }];
                if self.valid() {
                    out.push(Stamped {
                        t,
                        rx,
                        event: Event::Snapshot,
                    });
                }
                Ok(Some(out))
            }
            Record::Public {
                raw, receive_ns, ..
            } => {
                let rx = receive_ns / 1_000_000;
                let frame = match self.adapter.decode(&raw, receive_ns) {
                    Ok(Some(f)) => f,
                    Ok(None) => return Ok(Some(vec![])),
                    Err(e) => {
                        self.count(&format!("refused: {e}"));
                        return Ok(Some(vec![]));
                    }
                };
                let mut out = Vec::new();
                for fact in &frame.facts {
                    match fact {
                        mm_core::input::Fact::BookSnapshot(_) => {
                            self.count("snapshots");
                            let t = self.clock;
                            self.mirror();
                            out.push(Stamped {
                                t,
                                rx,
                                event: Event::Snapshot,
                            });
                        }
                        mm_core::input::Fact::BookDelta(d) => {
                            self.count("deltas");
                            let depth = exchange_connectors::protocol::DepthDelta::parse(&raw)?;
                            let t = self.clock.max(depth.transaction_ms);
                            self.clock = t;
                            for (side, levels) in [(1i8, &d.bids), (-1i8, &d.asks)] {
                                for l in levels {
                                    let price = self.ticks(l.price);
                                    let qty = self.quantity(l.quantity);
                                    let old = self.book.set(side, price, qty);
                                    out.push(Stamped {
                                        t,
                                        rx,
                                        event: Event::Delta(side, price, qty, old),
                                    });
                                }
                            }
                        }
                        mm_core::input::Fact::PublicTrade(p) => {
                            self.count("trades");
                            let trade = exchange_connectors::protocol::AggTrade::parse(&raw)?;
                            let t = self.clock.max(trade.transaction_ms);
                            self.clock = t;
                            let total = self.quantity(p.quantity);
                            let qty = match &trade.normal_quantity {
                                Some(n) => {
                                    let q = n.atoms as f64 / 10f64.powi(i32::from(n.scale));
                                    if q < total {
                                        self.count("trades_with_rpi_quantity");
                                    }
                                    q
                                }
                                None => total,
                            };
                            out.push(Stamped {
                                t,
                                rx,
                                event: Event::Trade {
                                    price: self.ticks(p.price),
                                    qty,
                                    taker: if p.side > 0 { 1 } else { -1 },
                                    book_trade: true,
                                    snapshot: false,
                                },
                            });
                        }
                        mm_core::input::Fact::OfficialMark(m) => {
                            // Publication times do not move the clock (a
                            // later E would make earlier trades look old).
                            let t = self.clock;
                            out.push(Stamped {
                                t,
                                rx,
                                event: Event::Mark(m.price_atoms as f64 / self.units.tick as f64),
                            });
                        }
                        mm_core::input::Fact::BookInvalid(reason) => {
                            self.count(&format!("book_invalid: {reason}"));
                            out.push(Stamped {
                                t: self.clock,
                                rx,
                                event: Event::Invalid,
                            });
                        }
                        _ => {}
                    }
                }
                Ok(Some(out))
            }
        }
    }
}

/// Where a hypothetical order is assumed to stand in its price level's
/// queue. Our order is not in the recorded feed, so its position is
/// unknown; the two outer models bracket it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueModel {
    /// `QueueEstimate` of `l2book.py`: behind everything visible at
    /// placement; level decreases not explained by a trade within
    /// `match_ms` are cancellations, charged to the queue behind us first.
    #[default]
    Estimate,
    /// Behind everything visible at placement, and only trades at our
    /// price move us forward (no cancellation ahead of us ever counts).
    /// Fewest fills, and the fills that remain are the ones that ate the
    /// whole visible level: the unfavourable bound of the per-fill value.
    Back,
    /// First in the queue: every trade at our price fills us. Most fills,
    /// including those that only touched the level: the favourable bound
    /// of the per-fill value (not of the total, which also scales with the
    /// number of fills).
    Front,
}

/// Conservative queue position of one hypothetical resting order
/// (`QueueEstimate` of `l2book.py`, or one of the bounds of
/// [`QueueModel`]). Times in ms: `t` exchange, `rx` local receive.
#[derive(Debug, Clone)]
pub struct Queue {
    pub model: QueueModel,
    pub side: i8,
    pub price: i64,
    pub qty: f64,
    pub t0: u64,
    level: f64,
    ahead: f64,
    pub filled: f64,
    match_ms: u64,
    pend_trade: VecDeque<(u64, f64)>,
    pend_dec: VecDeque<(u64, f64)>,
}
const EPS: f64 = 1e-12;
impl Queue {
    pub fn new(side: i8, price: i64, qty: f64, t0: u64, level: f64, match_ms: u64) -> Self {
        Self::with_model(QueueModel::Estimate, side, price, qty, t0, level, match_ms)
    }
    pub fn with_model(
        model: QueueModel,
        side: i8,
        price: i64,
        qty: f64,
        t0: u64,
        level: f64,
        match_ms: u64,
    ) -> Self {
        Self {
            model,
            side,
            price,
            qty,
            t0,
            level,
            ahead: if model == QueueModel::Front {
                0.0
            } else {
                level
            },
            filled: 0.0,
            match_ms,
            pend_trade: VecDeque::new(),
            pend_dec: VecDeque::new(),
        }
    }
    pub fn remaining(&self) -> f64 {
        self.qty - self.filled
    }
    pub fn done(&self) -> bool {
        self.filled >= self.qty - EPS
    }
    pub fn ahead(&self) -> f64 {
        self.ahead
    }
    /// Settles every pending match as if `match_ms` had passed after `rx`.
    pub fn finish(&mut self, rx: u64) {
        self.expire(rx + self.match_ms + 1);
    }
    pub fn behind(&self) -> f64 {
        let dec: f64 = self.pend_dec.iter().map(|x| x.1).sum();
        let trade: f64 = self.pend_trade.iter().map(|x| x.1).sum();
        (self.level + dec - trade - self.ahead).max(0.0)
    }
    pub fn expire(&mut self, rx: u64) {
        while let Some(&(t, x)) = self.pend_dec.front() {
            if rx.saturating_sub(t) <= self.match_ms {
                break;
            }
            let behind = self.behind();
            self.pend_dec.pop_front();
            let from_ahead = (x - behind).max(0.0);
            self.ahead = (self.ahead - from_ahead).max(0.0);
        }
        while let Some(&(t, _)) = self.pend_trade.front() {
            if rx.saturating_sub(t) <= self.match_ms {
                break;
            }
            self.pend_trade.pop_front();
        }
    }
    pub fn on_level(&mut self, new_qty: f64, rx: u64) {
        self.expire(rx);
        let d = new_qty - self.level;
        self.level = new_qty;
        // The bounds never move us on a decrease: Back counts trades only,
        // Front has nothing ahead.
        if d < 0.0 && self.model == QueueModel::Estimate {
            let mut dec = -d;
            while dec > EPS {
                let Some(front) = self.pend_trade.front_mut() else {
                    break;
                };
                let m = dec.min(front.1);
                front.1 -= m;
                dec -= m;
                if front.1 <= EPS {
                    self.pend_trade.pop_front();
                }
            }
            if dec > EPS {
                self.pend_dec.push_back((rx, dec));
            }
        }
    }
    /// Returns the quantity of ours this trade filled.
    pub fn on_trade(
        &mut self,
        t: u64,
        price: i64,
        qty: f64,
        taker: i8,
        book_trade: bool,
        rx: u64,
    ) -> f64 {
        self.expire(rx);
        if !book_trade || t <= self.t0 || taker != -self.side || self.done() {
            return 0.0;
        }
        let through = if self.side > 0 {
            price < self.price
        } else {
            price > self.price
        };
        if through {
            let f = self.remaining();
            self.filled = self.qty;
            return f;
        }
        if price != self.price {
            return 0.0;
        }
        let a = qty.min(self.ahead);
        self.ahead -= a;
        let excess = qty - a;
        let mut f = 0.0;
        if excess > EPS {
            f = excess.min(self.remaining());
            self.filled += f;
        }
        let mut q = qty;
        while q > EPS {
            let Some(front) = self.pend_dec.front_mut() else {
                break;
            };
            let m = q.min(front.1);
            front.1 -= m;
            q -= m;
            if front.1 <= EPS {
                self.pend_dec.pop_front();
            }
        }
        if q > EPS {
            self.pend_trade.push_back((rx, q));
        }
        f
    }
    /// Feeds one event; returns the quantity filled by it.
    pub fn feed(&mut self, e: &Stamped) -> f64 {
        match &e.event {
            Event::Delta(side, price, qty, _) => {
                if *side == self.side && *price == self.price {
                    self.on_level(*qty, e.rx);
                } else {
                    self.expire(e.rx);
                }
                0.0
            }
            Event::Trade {
                price,
                qty,
                taker,
                book_trade,
                snapshot,
            } => {
                if *snapshot {
                    return 0.0;
                }
                self.on_trade(e.t, *price, *qty, *taker, *book_trade, e.rx)
            }
            _ => 0.0,
        }
    }
}

/// Mid-price history of a valid book (exchange ms, mid in ticks), for
/// markouts at later horizons.
#[derive(Debug, Default)]
pub struct Mids {
    points: VecDeque<(u64, Option<f64>)>,
    keep_ms: u64,
}
impl Mids {
    pub fn new(keep_ms: u64) -> Self {
        Self {
            points: VecDeque::new(),
            keep_ms,
        }
    }
    pub fn push(&mut self, t: u64, mid: Option<f64>) {
        if self.points.back().is_some_and(|p| p.1 == mid) {
            return;
        }
        self.points.push_back((t, mid));
        while self
            .points
            .front()
            .is_some_and(|p| t.saturating_sub(p.0) > self.keep_ms)
            && self.points.len() > 1
        {
            self.points.pop_front();
        }
    }
    /// The mid in force at `t` (last point at or before it).
    pub fn at(&self, t: u64) -> Option<f64> {
        let i = self.points.partition_point(|p| p.0 <= t);
        if i == 0 {
            return None;
        }
        self.points[i - 1].1
    }
}

/// Hypothetical order sampling for the adverse selection estimate.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SamplingOptions {
    pub symbol: String,
    /// Price tick and lot size of the instrument
    /// `10^-contractValueTradePrecision`). For a Binance recording the tick
    /// is `units.tick` atoms (prices arrive in ticks) and `lot` is the
    /// quantity unit order sizes and trade-size bins are counted in.
    pub tick: f64,
    pub lot: f64,
    /// Order size in lots.
    pub order_lots: f64,
    /// A new hypothetical order per side and level every this many ms.
    pub interval_ms: u64,
    /// Longest rest of a hypothetical order before it is abandoned.
    pub maximum_rest_ms: u64,
    /// Levels against the own touch to sample (1 improve, 0 join, -1 behind).
    pub levels: Vec<i64>,
    pub match_ms: u64,
    pub latency_ms: u64,
    pub horizons_s: Vec<f64>,
    pub bins: Bins,
    /// Queue position assumed for the hypothetical orders.
    #[serde(default)]
    pub queue: QueueModel,
    /// Binance only: the instrument's integer units (price and quantity
    /// decimals, tick and lot in atoms) the production decoder needs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub units: Option<Units>,
    /// Exchange-time window (ms) of the decisions. A sample whose longest
    /// horizon ends at or after `until_ms` is dropped, so that no estimate
    /// reads prices of a later (held-out) segment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SamplingReport {
    pub placed: u64,
    pub refused_marketable: u64,
    pub filled: u64,
    pub abandoned: u64,
    pub invalidated: u64,
    pub dropped_horizon: u64,
    /// Samples dropped because a horizon ended at or after `until_ms`.
    #[serde(default)]
    pub dropped_window: u64,
    pub samples: u64,
    /// Per side and level (`"<side>:<level>"`): exchange ms the live
    /// hypothetical orders rested, and how many of them were filled. Their
    /// ratio is the replayed fill intensity under the queue estimate.
    pub rest_ms: BTreeMap<String, u64>,
    pub fills: BTreeMap<String, u64>,
    /// Visible quantity at the order's price when it went live, summed per
    /// side and level, with the count (their ratio is the mean level size
    /// the queue model starts behind), in base units.
    #[serde(default)]
    pub level_quantity_sum: BTreeMap<String, f64>,
    #[serde(default)]
    pub level_quantity_count: BTreeMap<String, u64>,
    pub first_t_ms: Option<u64>,
    pub last_t_ms: Option<u64>,
    pub replay: BTreeMap<String, u64>,
}

struct Pending {
    /// Decision time: the order activates at decision + latency.
    decided: u64,
    side: i8,
    /// Fixed at the decision.
    price: i64,
    key: CellKey,
    mid0: f64,
}
struct Live {
    queue: Queue,
    key: CellKey,
    mid0: f64,
}
struct Markout {
    key: CellKey,
    placed_t: u64,
    fill_t: u64,
    price: f64,
    mid0: f64,
    mid_fill: f64,
    from_placement: Vec<Option<f64>>,
    from_fill: Vec<Option<f64>>,
    from_price: Vec<Option<f64>>,
}

/// Cell of a quote decided now (side, level against own touch).
fn cell(
    book: &Book,
    side: i8,
    level: i64,
    bins: &Bins,
    since_change_ms: Option<u64>,
) -> Option<(CellKey, i64)> {
    let (bid, bq) = book.best_bid()?;
    let (ask, aq) = book.best_ask()?;
    let spread = ask - bid;
    if spread < 1 {
        return None;
    }
    let price = if side > 0 { bid + level } else { ask - level };
    // An improving order must stay behind the opposite touch.
    if (side > 0 && price >= ask) || (side < 0 && price <= bid) {
        return None;
    }
    Some((
        CellKey {
            side,
            level_ticks: level,
            spread_ticks: bins.spread_bin(spread),
            imbalance_bin: bins.imbalance_bin(bq, aq)?,
            volume_bin: None,
            reference_bin: bins.reference_bin(None),
            hidden: None,
            since_change_bin: bins.since_change_bin(since_change_ms),
        },
        price,
    ))
}

fn rested(report: &mut SamplingReport, key: &CellKey, ms: u64, filled: bool) {
    let k = format!("{}:{}", key.side, key.level_ticks);
    *report.rest_ms.entry(k.clone()).or_default() += ms;
    if filled {
        *report.fills.entry(k).or_default() += 1;
    }
}
/// Replayed fill intensity per second of hypothetical orders of `side` at
/// `level` (fills over rested seconds); `None` without rest time.
pub fn fill_intensity(report: &SamplingReport, side: i8, level: i64) -> Option<f64> {
    let k = format!("{side}:{level}");
    let ms = *report.rest_ms.get(&k)?;
    (ms > 0).then(|| *report.fills.get(&k).unwrap_or(&0) as f64 / (ms as f64 / 1_000.0))
}
/// Replays a recording `reader` (and market `market_reader`) and emits one [`Sample`]
/// per filled hypothetical order whose every horizon could be marked.
pub fn sample(
    reader: impl std::io::BufRead,
    market: impl std::io::BufRead,
    options: &SamplingOptions,
) -> Result<(Vec<Sample>, SamplingReport)> {
    let units = options.units.ok_or("units required for Binance feed")?;
    let mut feed = BinanceFeed::new(reader, market, &options.symbol, units)?;
    sample_feed(&mut feed, options)
}
/// [`sample`] on any [`Feed`].
pub fn sample_feed(
    feed: &mut (impl Feed + ?Sized),
    options: &SamplingOptions,
) -> Result<(Vec<Sample>, SamplingReport)> {
    options.bins.validate()?;
    if options.order_lots <= 0.0
        || options.lot <= 0.0
        || options.interval_ms == 0
        || options.maximum_rest_ms == 0
        || options.levels.is_empty()
        || options.horizons_s.is_empty()
        || options.horizons_s.iter().any(|h| h.is_nan() || *h <= 0.0)
    {
        return Err("invalid sampling options".into());
    }
    let horizons_ms: Vec<u64> = options
        .horizons_s
        .iter()
        .map(|h| (h * 1_000.0).round() as u64)
        .collect();
    let longest = *horizons_ms.iter().max().unwrap_or(&0);
    let in_window =
        |t: u64| options.from_ms.is_none_or(|f| t >= f) && options.until_ms.is_none_or(|u| t < u);
    let mut mids = Mids::new(longest + 10_000);
    let mut report = SamplingReport::default();
    let mut pending: Vec<Pending> = Vec::new();
    let mut live: Vec<Live> = Vec::new();
    let mut markouts: VecDeque<Markout> = VecDeque::new();
    let mut samples = Vec::new();
    let mut next_sample: Option<u64> = None;
    // Exchange time the touch mid last changed (None: unknown, e.g.
    // right after the book became valid).
    let mut last_change: Option<u64> = None;
    let mut last_mid: Option<f64> = None;
    let qty = options.order_lots * options.lot;
    let resolve = |markouts: &mut VecDeque<Markout>,
                   mids: &Mids,
                   now: u64,
                   samples: &mut Vec<Sample>,
                   report: &mut SamplingReport,
                   end: bool| {
        // Markouts whose longest horizon has passed are complete.
        let mut i = 0;
        while i < markouts.len() {
            let m = &mut markouts[i];
            for (h, ms) in horizons_ms.iter().enumerate() {
                if m.from_fill[h].is_none() && now >= m.fill_t + ms {
                    let side = f64::from(m.key.side);
                    if let Some(mid) = mids.at(m.fill_t + ms) {
                        m.from_placement[h] = Some(side * (mid - m.mid0) / m.mid0 * 1e4);
                        m.from_fill[h] = Some(side * (mid - m.mid_fill) / m.mid_fill * 1e4);
                        m.from_price[h] = Some(side * (mid - m.price) / m.price * 1e4);
                    }
                }
            }
            let complete = m.from_fill.iter().all(Option::is_some);
            let expired = now >= m.fill_t + longest;
            if complete || expired || end {
                let m = markouts.remove(i).expect("index in range");
                if complete && options.until_ms.is_some_and(|u| m.fill_t + longest >= u) {
                    report.dropped_window += 1;
                } else if complete {
                    samples.push(Sample {
                        key: m.key,
                        time_ns: m.placed_t * 1_000_000,
                        from_placement_bp: m.from_placement.into_iter().flatten().collect(),
                        from_fill_bp: m.from_fill.into_iter().flatten().collect(),
                        from_price_bp: m.from_price.into_iter().flatten().collect(),
                    });
                    report.samples += 1;
                } else {
                    report.dropped_horizon += 1;
                }
            } else {
                i += 1;
            }
        }
    };
    while let Some(events) = feed.next_events()? {
        for e in events {
            if matches!(e.event, Event::Mark(_)) {
                continue;
            }
            // Markers before the first stamped message carry no time.
            if e.t > 0 {
                report.first_t_ms.get_or_insert(e.t);
                report.last_t_ms = Some(e.t);
            }
            let valid = feed.valid();
            if matches!(e.event, Event::Invalid | Event::End) {
                // The level is unknown: every live estimate stops.
                report.invalidated += (live.len() + pending.len()) as u64;
                for l in &live {
                    rested(&mut report, &l.key, e.t - l.queue.t0.min(e.t), false);
                }
                live.clear();
                pending.clear();
                mids.push(e.t, None);
                last_change = None;
                last_mid = None;
                // Markouts whose horizon has not been reached are lost.
                resolve(&mut markouts, &mids, e.t, &mut samples, &mut report, true);
                continue;
            }
            // Feed live queues with the event (the book already applied it,
            // as the Python estimate sees it).
            let mid_before = mids.at(e.t);
            let mut k = 0;
            while k < live.len() {
                let l = &mut live[k];
                let f = l.queue.feed(&e);
                if f > 0.0 && l.queue.done() {
                    let l = live.swap_remove(k);
                    report.filled += 1;
                    rested(&mut report, &l.key, e.t - l.queue.t0.min(e.t), true);
                    let volume = match &e.event {
                        Event::Trade { qty, .. } => qty / options.lot,
                        _ => 0.0,
                    };
                    let mut key = l.key.clone();
                    key.volume_bin = Some(options.bins.volume_bin(volume));
                    if let Some(mid_fill) = mid_before {
                        markouts.push_back(Markout {
                            key,
                            placed_t: l.queue.t0,
                            fill_t: e.t,
                            price: l.queue.price as f64,
                            mid0: l.mid0,
                            mid_fill,
                            from_placement: vec![None; horizons_ms.len()],
                            from_fill: vec![None; horizons_ms.len()],
                            from_price: vec![None; horizons_ms.len()],
                        });
                    } else {
                        report.dropped_horizon += 1;
                    }
                    continue;
                }
                if e.t > l.queue.t0 + options.maximum_rest_ms {
                    let l = live.swap_remove(k);
                    rested(&mut report, &l.key, e.t - l.queue.t0.min(e.t), false);
                    report.abandoned += 1;
                    continue;
                }
                k += 1;
            }
            let mid = if valid { feed.book().mid() } else { None };
            if mid.is_some() && last_mid.is_some() && mid != last_mid {
                last_change = Some(e.t);
            }
            if mid.is_some() {
                last_mid = mid;
            }
            mids.push(e.t, mid);
            resolve(&mut markouts, &mids, e.t, &mut samples, &mut report, false);
            if !valid {
                continue;
            }
            // Pending decisions become live after the latency.
            let mut k = 0;
            while k < pending.len() {
                if e.t < pending[k].decided + options.latency_ms {
                    k += 1;
                    continue;
                }
                let p = pending.swap_remove(k);
                let price = p.price;
                let book = feed.book();
                let bid = book.best_bid().map_or(i64::MIN, |b| b.0);
                let ask = book.best_ask().map_or(i64::MAX, |a| a.0);
                if (p.side > 0 && price >= ask) || (p.side < 0 && price <= bid) {
                    report.refused_marketable += 1;
                    continue;
                }
                report.placed += 1;
                let level = book.quantity(p.side, price);
                let lk = format!("{}:{}", p.key.side, p.key.level_ticks);
                *report.level_quantity_sum.entry(lk.clone()).or_default() += level;
                *report.level_quantity_count.entry(lk).or_default() += 1;
                live.push(Live {
                    queue: Queue::with_model(
                        options.queue,
                        p.side,
                        price,
                        qty,
                        e.t,
                        level,
                        options.match_ms,
                    ),
                    key: p.key,
                    mid0: p.mid0,
                });
            }
            // New decisions on the sampling grid.
            let due = next_sample.is_none_or(|n| e.t >= n);
            if due
                && in_window(e.t)
                && let Some(mid0) = mid
            {
                next_sample = Some(e.t - e.t % options.interval_ms + options.interval_ms);
                let since = last_change.map(|c| e.t - c.min(e.t));
                for side in [1i8, -1] {
                    for &level in &options.levels {
                        if let Some((key, price)) =
                            cell(feed.book(), side, level, &options.bins, since)
                        {
                            pending.push(Pending {
                                decided: e.t,
                                side,
                                price,
                                key,
                                mid0,
                            });
                        }
                    }
                }
            }
        }
    }
    let now = report.last_t_ms.unwrap_or(0);
    resolve(&mut markouts, &mids, now, &mut samples, &mut report, true);
    report.abandoned += (live.len() + pending.len()) as u64;
    for l in &live {
        rested(&mut report, &l.key, now - l.queue.t0.min(now), false);
    }
    report.replay = feed.stats();
    Ok((samples, report))
}

/// Input of `markout-estimate`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EstimatePlan {
    pub sampling: SamplingOptions,
    pub options: mm_core::joint::adverse_selection::Options,
}
/// Output of `markout-estimate`. Its file's sha256 is what the admission
/// table ([`gate_of`]) and a model release name.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Estimate {
    pub format: String,
    pub inputs: Vec<crate::training_export::Input>,
    pub plan_sha256: String,
    pub plan: EstimatePlan,
    pub sampling: SamplingReport,
    /// Displacement from the admission mid (what the fee gate uses).
    pub from_placement: mm_core::joint::adverse_selection::Table,
    /// Displacement from the fill mid (what a model fill is valued with).
    pub from_fill: mm_core::joint::adverse_selection::Table,
    /// Per-fill edge before fees against the order's price (half spread
    /// plus displacement); absent in estimates written before it existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_price: Option<mm_core::joint::adverse_selection::Table>,
    pub calibration_from_placement: mm_core::joint::adverse_selection::Calibration,
    pub calibration_from_fill: mm_core::joint::adverse_selection::Calibration,
    pub caveats: Vec<String>,
}
pub const ESTIMATE_FORMAT: &str = "adverse-selection-v1";

/// Samples a recording and estimates both tables with their held-out
/// calibration. `input` describes the bytes read (path, size, sha256).
pub fn estimate(
    reader: impl std::io::BufRead,
    market: impl std::io::BufRead,
    plan: &EstimatePlan,
) -> Result<(Estimate, Vec<Sample>)> {
    let units = plan
        .sampling
        .units
        .ok_or("units required for Binance feed")?;
    let mut feed = BinanceFeed::new(reader, market, &plan.sampling.symbol, units)?;
    estimate_feed(&mut feed, plan)
}
/// [`estimate`] on any [`Feed`].
pub fn estimate_feed(
    feed: &mut (impl Feed + ?Sized),
    plan: &EstimatePlan,
) -> Result<(Estimate, Vec<Sample>)> {
    use mm_core::joint::adverse_selection::{self as a, Measure};
    plan.options.validate()?;
    if plan.options.horizons_s != plan.sampling.horizons_s {
        return Err("estimate horizons differ from the sampling horizons".into());
    }
    let (samples, report) = sample_feed(feed, &plan.sampling)?;
    let plan_bytes = serde_json::to_vec(plan).map_err(|e| e.to_string())?;
    let estimate = Estimate {
        format: ESTIMATE_FORMAT.into(),
        inputs: vec![],
        plan_sha256: exchange_connectors::hash(&plan_bytes),
        plan: plan.clone(),
        sampling: report,
        from_placement: a::table(&samples, Measure::FromPlacement, &plan.options)?,
        from_fill: a::table(&samples, Measure::FromFill, &plan.options)?,
        from_price: Some(a::table(&samples, Measure::FromPrice, &plan.options)?),
        calibration_from_placement: a::calibrate(&samples, Measure::FromPlacement, &plan.options)?,
        calibration_from_fill: a::calibrate(&samples, Measure::FromFill, &plan.options)?,
        caveats: vec![
            format!("Hypothetical orders on a public replay under the {:?} queue model (Estimate: l2book.py; Back: behind all visible, trades only; Front: first in queue): no market impact, no own toxicity (audit D2).", plan.sampling.queue),
            "Mid-price displacement of the touch mid, not the venue's official mark.".into(),
            "hidden is not conditioned (no filtered posterior per fill); reference_bin is absent without a reference source.".into(),
            "Replay results are not production evidence; not verified against a live venue.".into(),
        ],
    };
    Ok((estimate, samples))
}
/// Admission table of an estimate file (`bytes` are the file as written).
pub fn gate_of(bytes: &[u8]) -> Result<mm_core::joint::adverse_selection::GateTable> {
    let estimate: Estimate = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    if estimate.format != ESTIMATE_FORMAT {
        return Err("not an adverse selection estimate".into());
    }
    mm_core::joint::adverse_selection::gate_table(
        &estimate.from_placement,
        &estimate.plan.sampling.bins,
        &exchange_connectors::hash(bytes),
    )
}

/// One scenario cell of an estimate checked on a later, disjoint control
/// replay (`markout-validate`). Values are the per-fill edge before fees
/// against the order's price (`from_price`), bp.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ValidatedCell {
    pub key: CellKey,
    pub estimate_samples: usize,
    pub estimate_blocks: usize,
    /// Worst lower bound over the horizons, on the estimation replay.
    pub estimate_worst_lower_bp: Option<f64>,
    pub estimate_mean_bp: Vec<f64>,
    pub control_samples: usize,
    pub control_blocks: usize,
    pub control_mean_bp: Vec<f64>,
    pub control_lower_bp: Vec<Option<f64>>,
    /// Estimation lower bound above maker fee + margin at every horizon.
    pub estimate_positive: bool,
    /// Every control horizon mean above the maker fee.
    pub control_positive: bool,
    /// Every control horizon lower bound above the maker fee.
    pub control_lower_positive: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Validation {
    pub estimate_sha256: String,
    pub control_sha256: String,
    pub queue: QueueModel,
    pub maker_fee_millibp: i64,
    pub margin_millibp: i64,
    pub horizons_s: Vec<f64>,
    /// Scenario cells (every pre-quote dimension) with a bound on the
    /// estimation replay, best estimation bound first.
    pub cells: Vec<ValidatedCell>,
    /// Gate cells (the kernel's resolution), same rule.
    pub gate_cells: Vec<ValidatedCell>,
    pub estimate_positive: usize,
    pub estimate_and_control_positive: usize,
    pub estimate_and_control_lower_positive: usize,
}
/// Checks an estimate's cells on a control estimate made with the same
/// sampling plan on a later replay (nothing of the control is used to
/// form the estimate's bounds).
pub fn validate(
    estimate_bytes: &[u8],
    control_bytes: &[u8],
    maker_fee_millibp: i64,
    margin_millibp: i64,
) -> Result<Validation> {
    let parse = |b: &[u8]| -> Result<Estimate> {
        let e: Estimate = serde_json::from_slice(b).map_err(|e| e.to_string())?;
        if e.format != ESTIMATE_FORMAT {
            return Err("not an adverse selection estimate".into());
        }
        Ok(e)
    };
    let (e, c) = (parse(estimate_bytes)?, parse(control_bytes)?);
    let (ps, pc) = (&e.plan.sampling, &c.plan.sampling);
    if ps.symbol != pc.symbol
        || ps.bins != pc.bins
        || ps.horizons_s != pc.horizons_s
        || ps.levels != pc.levels
        || ps.queue != pc.queue
        || ps.order_lots != pc.order_lots
        || ps.latency_ms != pc.latency_ms
        || ps.match_ms != pc.match_ms
        || ps.maximum_rest_ms != pc.maximum_rest_ms
        || e.plan.options.horizons_s != c.plan.options.horizons_s
    {
        return Err("estimate and control were not sampled with the same plan".into());
    }
    // The estimation window ends (`until_ms`, or its last event) no later
    // than the control window starts (`from_ms`, or its first event).
    let estimate_end = ps.until_ms.or(e.sampling.last_t_ms.map(|t| t + 1));
    let control_start = pc.from_ms.or(c.sampling.first_t_ms);
    if !matches!((estimate_end, control_start), (Some(a), Some(b)) if a <= b) {
        return Err("the control replay does not start after the estimation replay".into());
    }
    let (Some(et), Some(ct)) = (&e.from_price, &c.from_price) else {
        return Err("estimate or control has no from-price table".into());
    };
    let fee = maker_fee_millibp as f64 / 1_000.0;
    let bar = (maker_fee_millibp + margin_millibp) as f64 / 1_000.0;
    let check = |cells: &[mm_core::joint::adverse_selection::CellEstimate],
                 control: &[mm_core::joint::adverse_selection::CellEstimate]|
     -> Vec<ValidatedCell> {
        let mut out: Vec<ValidatedCell> = cells
            .iter()
            .filter(|x| x.worst_lower_bp().is_some())
            .map(|x| {
                let k = control.iter().find(|y| y.key == x.key);
                let control_mean_bp: Vec<f64> = k
                    .map(|k| k.horizons.iter().map(|h| h.mean_bp).collect())
                    .unwrap_or_default();
                let control_lower_bp: Vec<Option<f64>> = k
                    .map(|k| k.horizons.iter().map(|h| h.lower_bp).collect())
                    .unwrap_or_default();
                let worst = x.worst_lower_bp();
                ValidatedCell {
                    key: x.key.clone(),
                    estimate_samples: x.samples,
                    estimate_blocks: x.blocks,
                    estimate_worst_lower_bp: worst,
                    estimate_mean_bp: x.horizons.iter().map(|h| h.mean_bp).collect(),
                    control_samples: k.map_or(0, |k| k.samples),
                    control_blocks: k.map_or(0, |k| k.blocks),
                    estimate_positive: worst.is_some_and(|w| w > bar),
                    control_positive: !control_mean_bp.is_empty()
                        && control_mean_bp.iter().all(|m| *m > fee),
                    control_lower_positive: !control_lower_bp.is_empty()
                        && control_lower_bp.iter().all(|l| l.is_some_and(|l| l > fee)),
                    control_mean_bp,
                    control_lower_bp,
                }
            })
            .collect();
        out.sort_by(|a, b| {
            b.estimate_worst_lower_bp
                .unwrap_or(f64::NEG_INFINITY)
                .total_cmp(&a.estimate_worst_lower_bp.unwrap_or(f64::NEG_INFINITY))
        });
        out
    };
    let cells = check(&et.scenario_cells, &ct.scenario_cells);
    let gate_cells = check(&et.gate_cells, &ct.gate_cells);
    let count = |f: &dyn Fn(&ValidatedCell) -> bool| cells.iter().filter(|c| f(c)).count();
    Ok(Validation {
        estimate_sha256: exchange_connectors::hash(estimate_bytes),
        control_sha256: exchange_connectors::hash(control_bytes),
        queue: ps.queue,
        maker_fee_millibp,
        margin_millibp,
        horizons_s: ps.horizons_s.clone(),
        estimate_positive: count(&|c| c.estimate_positive),
        estimate_and_control_positive: count(&|c| c.estimate_positive && c.control_positive),
        estimate_and_control_lower_positive: count(&|c| {
            c.estimate_positive && c.control_lower_positive
        }),
        cells,
        gate_cells,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // The QueueEstimate cases of tools/market-census/tests/test_l2.py, on
    // the port (prices in ticks; rx = t unless stated).
    #[test]
    fn queue_matches_the_python_estimate() {
        let mut q = Queue::new(1, 100, 5.0, 0, 10.0, 2000);
        q.on_trade(1, 100, 4.0, -1, true, 1);
        q.on_level(6.0, 2);
        assert_eq!((q.ahead(), q.filled, q.behind()), (6.0, 0.0, 0.0));
        q.on_trade(3, 100, 8.0, -1, true, 3);
        assert_eq!((q.ahead(), q.filled), (0.0, 2.0));
        q.on_trade(4, 100, 1.0, 1, true, 4);
        q.on_trade(5, 101, 1.0, -1, true, 5);
        assert_eq!(q.filled, 2.0);
        q.on_trade(6, 100, 10.0, -1, true, 6);
        assert!(q.done());

        let mut q = Queue::new(-1, 101, 1.0, 0, 10.0, 250);
        q.on_level(15.0, 100);
        assert_eq!(q.behind(), 5.0);
        q.on_level(12.0, 200);
        q.finish(200);
        assert_eq!((q.ahead(), q.behind()), (10.0, 2.0));
        q.on_level(4.0, 600);
        q.finish(600);
        assert_eq!((q.ahead(), q.behind()), (4.0, 0.0));

        let mut q = Queue::new(1, 100, 1.0, 0, 10.0, 2000);
        q.on_level(7.0, 100);
        q.on_trade(150, 100, 3.0, -1, true, 150);
        q.finish(150);
        assert_eq!((q.ahead(), q.behind(), q.filled), (7.0, 0.0, 0.0));

        let mut q = Queue::new(1, 100, 1.0, 0, 10.0, 2000);
        q.on_trade(10, 100, 3.0, -1, true, 10);
        q.on_level(12.0, 20);
        assert_eq!(q.ahead(), 7.0);
        q.finish(20);
        assert_eq!(q.behind(), 5.0);

        let run = |window| {
            let mut q = Queue::new(1, 100, 1.0, 0, 10.0, window);
            q.on_level(6.0, 2050);
            q.on_level(6.0, 2600);
            q.on_trade(2000, 100, 4.0, -1, true, 2750);
            q.finish(2750);
            q.ahead()
        };
        assert_eq!(run(2000), 6.0);
        assert_eq!(run(250), 2.0);

        let mut q = Queue::new(1, 100, 3.0, 0, 50.0, 2000);
        assert_eq!(q.on_trade(10, 99, 0.1, -1, true, 10), 3.0);
        assert!(q.done());

        let mut q = Queue::new(1, 100, 1.0, 0, 5.0, 2000);
        q.on_trade(10, 99, 50.0, -1, false, 10);
        assert_eq!((q.ahead(), q.filled), (5.0, 0.0));
        // Trades executed before we joined do not count.
        let mut q = Queue::new(1, 100, 1.0, 50, 5.0, 2000);
        q.on_trade(50, 100, 9.0, -1, true, 60);
        assert_eq!((q.ahead(), q.filled), (5.0, 0.0));
    }

    const S: &str = "BTCUSDC";
    /// Construct recorder records from test events using Binance's actual
    /// depth, aggregate-trade, mark-price, and REST snapshot wire schemas.
    fn line(msg: serde_json::Value, w_ms: u64) -> String {
        let feed = msg["feed"].as_str().unwrap();
        let at = msg["timestamp"]
            .as_u64()
            .or_else(|| msg["time"].as_u64())
            .unwrap_or(0);
        let (record, marker): (serde_json::Value, Option<String>) = match feed {
            "book_snapshot" => {
                let levels = |side: &str| -> Vec<[String; 2]> {
                    msg[side]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|l| {
                            [
                                l["price"].as_f64().unwrap().to_string(),
                                l["qty"].as_f64().unwrap().to_string(),
                            ]
                        })
                        .collect()
                };
                let body = serde_json::json!({"lastUpdateId": msg["seq"], "bids": levels("bids"), "asks": levels("asks")}).to_string();
                (serde_json::Value::Null, Some(body))
            }
            "book" => {
                let side = msg["side"].as_str().unwrap();
                let (b, a) = if side == "buy" {
                    (
                        vec![[msg["price"].to_string(), msg["qty"].to_string()]],
                        vec![],
                    )
                } else {
                    (
                        vec![],
                        vec![[msg["price"].to_string(), msg["qty"].to_string()]],
                    )
                };
                let seq = msg["seq"].as_u64().unwrap();
                let body = serde_json::json!({"e":"depthUpdate","E":at,"T":at,"s":S,"U":seq.saturating_sub(1),"u":seq,"pu":seq.saturating_sub(1),"b":b,"a":a});
                let stream = format!("{}@depth@100ms", S.to_ascii_lowercase());
                (serde_json::json!({"stream":stream,"data":body}), None)
            }
            "trade" => {
                let sell = msg["side"] == "sell";
                let body = serde_json::json!({"e":"aggTrade","E":at,"T":at,"s":S,"a":msg["seq"],"f":msg["seq"],"l":msg["seq"],"p":msg["price"].to_string(),"q":msg["qty"].to_string(),"nq":msg["qty"].to_string(),"m":sell});
                let stream = format!("{}@aggTrade", S.to_ascii_lowercase());
                (serde_json::json!({"stream":stream,"data":body}), None)
            }
            "ticker" => {
                let mark = msg["markPrice"].to_string();
                let body = serde_json::json!({"e":"markPriceUpdate","E":at,"T":at,"s":S,"p":mark,"i":mark,"r":"0"});
                let stream = format!("{}@markPrice@1s", S.to_ascii_lowercase());
                (serde_json::json!({"stream":stream,"data":body}), None)
            }
            _ => unreachable!("unrecognized test event: {feed}"),
        };
        if let Some(body) = marker {
            serde_json::json!({"c":1,"w":w_ms*1_000_000,"m":w_ms*1_000_000,"mk":"snapshot","s":S,"sw":w_ms*1_000_000,"sm":w_ms*1_000_000,"body":body}).to_string()
        } else {
            format!(
                "{{\"c\":1,\"w\":{},\"m\":{},\"r\":{}}}",
                w_ms * 1_000_000,
                w_ms * 1_000_000,
                record
            )
        }
    }
    fn snap(seq: u64, bids: &[(f64, f64)], asks: &[(f64, f64)], t: u64) -> serde_json::Value {
        let l = |v: &[(f64, f64)]| {
            v.iter()
                .map(|(p, q)| serde_json::json!({"price": p, "qty": q}))
                .collect::<Vec<_>>()
        };
        serde_json::json!({"feed": "book_snapshot", "product_id": S, "timestamp": t, "seq": seq,
            "bids": l(bids), "asks": l(asks)})
    }
    fn delta(seq: u64, side: &str, p: f64, q: f64, t: u64) -> serde_json::Value {
        serde_json::json!({"feed": "book", "product_id": S, "side": side, "seq": seq,
            "price": p, "qty": q, "timestamp": t})
    }
    fn trade(seq: u64, side: &str, p: f64, q: f64, t: u64) -> serde_json::Value {
        serde_json::json!({"feed": "trade", "product_id": S, "uid": format!("u{seq}"),
            "side": side, "type": "fill", "seq": seq, "time": t, "qty": q, "price": p})
    }

    fn bins() -> Bins {
        Bins {
            imbalance_permille: vec![-200, 200],
            spread_cap: 2,
            volume_lots: vec![5.0],
            reference_bp: vec![],
            since_change_ms: vec![],
        }
    }
    fn sampling() -> SamplingOptions {
        SamplingOptions {
            symbol: S.into(),
            tick: 1.0,
            lot: 1.0,
            order_lots: 1.0,
            interval_ms: 1_000,
            maximum_rest_ms: 10_000,
            levels: vec![0],
            match_ms: 2_000,
            latency_ms: 0,
            horizons_s: vec![1.0, 2.0],
            bins: bins(),
            queue: QueueModel::Estimate,
            units: Some(Units {
                price_decimals: 1,
                quantity_decimals: 3,
                tick: 10,
                lot: 1,
            }),
            from_ms: None,
            until_ms: None,
        }
    }

    // A join bid behind 2 lots, filled when 3 lots trade at the bid; the
    // mid then drops: an adverse markout from the admission mid of
    // -1 tick / 100.5 and from the fill mid as well.
    #[test]
    fn a_filled_hypothetical_order_yields_its_markouts() {
        let lines = [
            line(
                snap(
                    1,
                    &[(100.0, 2.0), (99.0, 4.0), (98.0, 1.0)],
                    &[(101.0, 2.0), (102.0, 1.0)],
                    1_000,
                ),
                1_000,
            ),
            line(delta(2, "buy", 100.0, 2.0, 1_100), 1_100),
            line(trade(1, "sell", 100.0, 3.0, 1_200), 1_200),
            line(delta(3, "buy", 100.0, 0.0, 1_201), 1_201),
            line(delta(4, "buy", 99.0, 4.0, 1_202), 1_202),
            line(delta(5, "sell", 100.0, 1.0, 1_203), 1_203),
            line(delta(6, "sell", 101.0, 0.0, 1_204), 1_204),
            line(delta(7, "buy", 98.0, 1.0, 3_500), 3_500),
        ];
        let text = lines.join("\n");
        let (samples, report) = sample(
            std::io::Cursor::new(text.clone()),
            std::io::Cursor::new(text),
            &sampling(),
        )
        .unwrap();
        assert_eq!(report.filled, 1, "{report:?}");
        assert_eq!(samples.len(), 1, "{report:?}");
        let s = &samples[0];
        assert_eq!(s.key.side, 1);
        assert_eq!(s.key.level_ticks, 0);
        assert_eq!(s.key.spread_ticks, 1);
        assert_eq!(s.key.imbalance_bin, 1);
        assert_eq!(s.key.volume_bin, Some(0));
        // One bid fills and later scheduled hypothetical quotes also
        // contribute to the total risk exposure in this replay window.
        assert_eq!(report.rest_ms["1:0"], 2_400, "{report:?}");
        assert_eq!(fill_intensity(&report, 1, 0), Some(1.0 / 2.4));
        // Mid at fill 100.5 -> 99.5 after; displacement -1/100.5 * 1e4.
        let expected = -1.0 / 100.5 * 1e4;
        assert!((s.from_placement_bp[0] - expected).abs() < 1e-9, "{s:?}");
        assert!((s.from_fill_bp[1] - expected).abs() < 1e-9, "{s:?}");
    }

    // Independent review test: a hypothetical post that would cross the
    // book when it becomes live (after `latency_ms`) is refused as
    // post-only, not placed (a crossing post would fill at once, as a taker).
    #[test]
    fn a_post_that_crosses_when_it_becomes_live_is_refused() {
        let lines = [
            line(
                snap(
                    1,
                    &[(100.0, 2.0), (99.0, 4.0), (98.0, 1.0)],
                    &[(101.0, 2.0), (102.0, 1.0)],
                    1_000,
                ),
                1_000,
            ),
            line(delta(2, "sell", 102.0, 2.0, 1_100), 1_100),
            line(delta(3, "sell", 101.0, 0.0, 1_110), 1_110),
            line(delta(4, "buy", 101.0, 1.0, 1_120), 1_120),
            line(delta(5, "buy", 99.0, 1.0, 1_600), 1_600),
        ];
        let mut options = sampling();
        options.latency_ms = 500;
        let (_, report) = sample(
            std::io::Cursor::new(lines.join("\n")),
            std::io::Cursor::new(lines.join("\n")),
            &options,
        )
        .unwrap();
        // The ask joined at 101 at 1000 is through the 101 bid at 1500.
        assert_eq!(report.refused_marketable, 1, "{report:?}");
        // The bid joined at 100 is still behind the touch and is placed.
        assert_eq!(report.placed, 3, "{report:?}");
    }

    // Queue bounds: Front is filled by the first trade at its price; Back
    // only once trades have eaten everything visible at placement, never
    // advanced by cancellations; Estimate charges cancellations not
    // matched by a trade to the queue behind first, then ahead.
    #[test]
    fn the_queue_bounds_bracket_the_estimate() {
        let mut front = Queue::with_model(QueueModel::Front, 1, 100, 1.0, 0, 10.0, 100);
        assert_eq!(front.on_trade(1, 100, 0.5, -1, true, 1), 0.5);
        let mut back = Queue::with_model(QueueModel::Back, 1, 100, 1.0, 0, 10.0, 100);
        let mut estimate = Queue::new(1, 100, 1.0, 0, 10.0, 100);
        for q in [&mut back, &mut estimate] {
            // 8 cancelled (no trade within match_ms), then 3 trade.
            q.on_level(2.0, 10);
            q.finish(10);
        }
        assert_eq!(back.ahead(), 10.0);
        assert_eq!(estimate.ahead(), 2.0);
        assert_eq!(estimate.on_trade(500, 100, 3.0, -1, true, 500), 1.0);
        assert_eq!(back.on_trade(500, 100, 3.0, -1, true, 500), 0.0);
        assert_eq!(back.ahead(), 7.0);
        // A trade through the price fills every model.
        assert_eq!(back.on_trade(600, 99, 0.1, -1, true, 600), 1.0);
    }

    // A real Binance DOGEUSDC excerpt through the production decoder: the
    // replay book is the canonical book after every record, the bridge to
    // the snapshot holds, and a removed diff invalidates the book.
    #[test]
    fn the_binance_feed_mirrors_the_production_book() {
        const DOGE: &str = include_str!(
            "../../exchange-connectors/tests/fixtures/recorded/bn-20261113-03-r1794538881-DOGEUSDC-excerpt.ndjson"
        );
        let units = Units {
            price_decimals: 6,
            quantity_decimals: 0,
            tick: 10,
            lot: 1,
        };
        let check = |text: String| -> (u64, u64, bool) {
            let mut feed = BinanceFeed::new(
                std::io::Cursor::new(text),
                std::io::Cursor::new(String::new()),
                "DOGEUSDC",
                units,
            )
            .unwrap();
            let (mut deltas, mut invalid) = (0, 0);
            while let Some(events) = feed.next_events().unwrap() {
                for e in &events {
                    match e.event {
                        Event::Delta(..) => deltas += 1,
                        Event::Invalid => invalid += 1,
                        _ => {}
                    }
                }
                if feed.valid() {
                    let c = feed.canonical();
                    let bids: Vec<(i64, f64)> =
                        c.bids.iter().map(|(p, q)| (p / 10, *q as f64)).collect();
                    let mine: Vec<(i64, f64)> =
                        feed.book().bids.iter().map(|(p, q)| (*p, *q)).collect();
                    assert_eq!(bids, mine);
                    let asks: Vec<(i64, f64)> =
                        c.asks.iter().map(|(p, q)| (p / 10, *q as f64)).collect();
                    let mine: Vec<(i64, f64)> =
                        feed.book().asks.iter().map(|(p, q)| (*p, *q)).collect();
                    assert_eq!(asks, mine);
                }
            }
            (deltas, invalid, feed.valid())
        };
        let (deltas, invalid, valid) = check(DOGE.to_owned());
        assert!(deltas > 50, "{deltas}");
        assert_eq!(invalid, 0);
        assert!(valid);
        // Remove one diff after the snapshot marker: a pu gap there.
        let lines: Vec<&str> = DOGE.lines().collect();
        let marker = lines
            .iter()
            .position(|l| l.contains("\"mk\":\"snapshot\""))
            .unwrap();
        let last_diff = lines
            .iter()
            .rposition(|l| l.contains("depthUpdate"))
            .unwrap();
        assert!(last_diff > marker + 2);
        let cut: Vec<&str> = lines
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != last_diff - 1 || !lines[*i].contains("depthUpdate"))
            .map(|(_, l)| *l)
            .collect();
        let (_, invalid, valid) = check(cut.join("\n"));
        assert!(invalid >= 1 || lines[last_diff - 1].contains("bookTicker"));
        let _ = valid;
    }

    // Decisions outside [from_ms, until_ms) are not taken, and a fill whose
    // horizon reaches until_ms is dropped (no estimate reads a later
    // segment's prices). The time since the last mid change is binned.
    #[test]
    fn the_sampling_window_keeps_the_estimate_off_later_prices() {
        let lines = [
            line(
                snap(
                    1,
                    &[(100.0, 2.0), (99.0, 4.0), (98.0, 1.0)],
                    &[(101.0, 2.0), (102.0, 1.0)],
                    1_000,
                ),
                1_000,
            ),
            line(delta(2, "buy", 100.0, 2.0, 1_100), 1_100),
            line(trade(1, "sell", 100.0, 3.0, 1_200), 1_200),
            line(delta(3, "buy", 100.0, 0.0, 1_201), 1_201),
            line(delta(4, "buy", 99.0, 4.0, 1_202), 1_202),
            line(delta(5, "sell", 100.0, 1.0, 1_203), 1_203),
            line(delta(6, "sell", 101.0, 0.0, 1_204), 1_204),
            line(delta(7, "buy", 98.0, 1.0, 3_500), 3_500),
        ];
        let text = lines.join("\n");
        let mut o = sampling();
        o.until_ms = Some(3_000);
        let (samples, report) = sample(
            std::io::Cursor::new(text.clone()),
            std::io::Cursor::new(text.clone()),
            &o,
        )
        .unwrap();
        assert!(samples.is_empty());
        assert_eq!(report.dropped_window, 1, "{report:?}");
        let mut o = sampling();
        o.from_ms = Some(1_500);
        let (samples, _) = sample(
            std::io::Cursor::new(text.clone()),
            std::io::Cursor::new(text.clone()),
            &o,
        )
        .unwrap();
        assert!(samples.iter().all(|s| s.time_ns >= 1_500_000_000));
        let mut o = sampling();
        o.bins.since_change_ms = vec![100];
        let (samples, _) = sample(
            std::io::Cursor::new(text.clone()),
            std::io::Cursor::new(text),
            &o,
        )
        .unwrap();
        // The only fill was decided right after the snapshot: unknown.
        assert_eq!(samples[0].key.since_change_bin, None);
        assert_eq!(samples[0].from_price_bp.len(), 2);
        // Edge from the order's price 100 to the mid 99.5 at both horizons.
        assert!((samples[0].from_price_bp[0] - (-0.5 / 100.0 * 1e4)).abs() < 1e-9);
    }

    fn estimate_bytes(values: &[f64], start_ms: u64, queue: QueueModel) -> Vec<u8> {
        use mm_core::joint::adverse_selection::{self as a, Measure, Options};
        let options = Options {
            horizons_s: vec![1.0, 2.0],
            block_ns: 1_000_000_000,
            z: 1.645,
            prior_mean_bp: -1.0,
            prior_samples: 1.0,
            minimum_blocks: 3,
            interval: (0.1, 0.9),
            holdout_fraction: 0.3,
        };
        let samples: Vec<Sample> = values
            .iter()
            .enumerate()
            .map(|(i, v)| Sample {
                key: CellKey {
                    side: 1,
                    level_ticks: 0,
                    spread_ticks: 1,
                    imbalance_bin: 1,
                    volume_bin: Some(0),
                    reference_bin: None,
                    hidden: None,
                    since_change_bin: Some(2),
                },
                time_ns: (start_ms + 500 * i as u64) * 1_000_000,
                from_placement_bp: vec![*v, *v],
                from_fill_bp: vec![*v, *v],
                from_price_bp: vec![*v, *v],
            })
            .collect();
        let mut sampling = sampling();
        sampling.queue = queue;
        let e = Estimate {
            format: ESTIMATE_FORMAT.into(),
            inputs: vec![],
            plan_sha256: "0".repeat(64),
            plan: EstimatePlan {
                sampling,
                options: options.clone(),
            },
            sampling: SamplingReport {
                first_t_ms: Some(start_ms),
                last_t_ms: Some(start_ms + 500 * values.len() as u64),
                ..Default::default()
            },
            from_placement: a::table(&samples, Measure::FromPlacement, &options).unwrap(),
            from_fill: a::table(&samples, Measure::FromFill, &options).unwrap(),
            from_price: Some(a::table(&samples, Measure::FromPrice, &options).unwrap()),
            calibration_from_placement: a::calibrate(&samples, Measure::FromPlacement, &options)
                .unwrap(),
            calibration_from_fill: a::calibrate(&samples, Measure::FromFill, &options).unwrap(),
            caveats: vec![],
        };
        serde_json::to_vec(&e).unwrap()
    }

    // A cell positive on the estimation replay counts only when the later
    // control replay is positive too; mismatched plans and a control that
    // does not come later are refused.
    #[test]
    fn validation_needs_a_later_control_with_the_same_plan() {
        let good: Vec<f64> = (0..40).map(|i| 2.0 + (i % 3) as f64 * 0.1).collect();
        let bad: Vec<f64> = (0..40).map(|i| -1.0 - (i % 3) as f64 * 0.1).collect();
        let e = estimate_bytes(&good, 0, QueueModel::Back);
        let v = validate(
            &e,
            &estimate_bytes(&good, 100_000, QueueModel::Back),
            0,
            100,
        )
        .unwrap();
        assert_eq!(
            (v.estimate_positive, v.estimate_and_control_positive),
            (1, 1)
        );
        assert_eq!(v.cells[0].key.since_change_bin, Some(2));
        let v = validate(&e, &estimate_bytes(&bad, 100_000, QueueModel::Back), 0, 100).unwrap();
        assert_eq!(
            (v.estimate_positive, v.estimate_and_control_positive),
            (1, 0)
        );
        // A 2.5 bp maker fee: the estimate itself is no longer positive.
        let v = validate(
            &e,
            &estimate_bytes(&good, 100_000, QueueModel::Back),
            2_500,
            100,
        )
        .unwrap();
        assert_eq!(v.estimate_positive, 0);
        assert!(
            validate(
                &e,
                &estimate_bytes(&good, 100_000, QueueModel::Front),
                0,
                100
            )
            .is_err()
        );
        assert!(validate(&e, &estimate_bytes(&good, 0, QueueModel::Back), 0, 100).is_err());
        // Windows decide when the recordings overlap at a file boundary:
        // the estimate ends at 30 s, the control decides from 30 s on.
        let mut est: Estimate = serde_json::from_slice(&e).unwrap();
        est.plan.sampling.until_ms = Some(30_000);
        let mut ctl: Estimate =
            serde_json::from_slice(&estimate_bytes(&good, 19_000, QueueModel::Back)).unwrap();
        ctl.plan.sampling.from_ms = Some(30_000);
        let bytes = |x: &Estimate| serde_json::to_vec(x).unwrap();
        assert!(validate(&bytes(&est), &bytes(&ctl), 0, 100).is_ok());
        ctl.plan.sampling.from_ms = Some(29_999);
        assert!(validate(&bytes(&est), &bytes(&ctl), 0, 100).is_err());
    }
}
