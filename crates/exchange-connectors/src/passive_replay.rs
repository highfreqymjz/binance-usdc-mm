//! Offline replay of a `tools/market-census/record_l2.py` Kraken Futures
//! recording with hypothetical passive orders (audits C3 and A7). Never
//! connects, authenticates or sends.
//!
//! The book rebuild and the queue estimate are a line-by-line port of
//! `tools/market-census/l2book.py` (`KFReplay`, `QueueEstimate`) with the
//! same deliberately unfavourable assumptions:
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
use crate::Result;
use mm_core::joint::adverse_selection::{Bins, CellKey, Sample};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet, VecDeque};

/// Kraken book trades (block and termination trades do not execute
/// against the book).
const BOOK_TRADE_TYPES: [&str; 2] = ["fill", "liquidation"];

#[derive(Debug, Deserialize)]
struct Line {
    c: Option<u64>,
    w: Option<u64>,
    mk: Option<String>,
    s: Option<String>,
    r: Option<Msg>,
    rs: Option<String>,
}
#[derive(Debug, Deserialize)]
struct Level {
    price: f64,
    qty: f64,
}
#[derive(Debug, Deserialize)]
struct TradeRow {
    product_id: Option<String>,
    price: f64,
    qty: f64,
    side: Option<String>,
    uid: Option<String>,
    seq: Option<u64>,
    time: Option<u64>,
    #[serde(rename = "type")]
    kind: Option<String>,
}
#[derive(Debug, Deserialize)]
struct Msg {
    event: Option<String>,
    feed: Option<String>,
    product_id: Option<String>,
    seq: Option<u64>,
    side: Option<String>,
    price: Option<f64>,
    qty: Option<f64>,
    timestamp: Option<u64>,
    time: Option<u64>,
    uid: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    bids: Option<Vec<Level>>,
    asks: Option<Vec<Level>>,
    trades: Option<Vec<TradeRow>>,
    #[serde(rename = "markPrice")]
    mark_price: Option<f64>,
}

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

/// Rebuilds one symbol's book from recording lines (`KFReplay`).
pub struct Replay {
    symbol: String,
    tick: f64,
    pub book: Book,
    pub valid: bool,
    seq: Option<u64>,
    uids: HashSet<String>,
    uid_order: VecDeque<String>,
    clock: u64,
    pub stats: BTreeMap<String, u64>,
}
impl Replay {
    pub fn new(symbol: &str, tick: f64) -> Result<Self> {
        if !(tick > 0.0 && tick.is_finite()) {
            return Err("invalid tick".into());
        }
        Ok(Self {
            symbol: symbol.into(),
            tick,
            book: Book::default(),
            valid: false,
            seq: None,
            uids: HashSet::new(),
            uid_order: VecDeque::new(),
            clock: 0,
            stats: BTreeMap::new(),
        })
    }
    fn ticks(&self, price: f64) -> Result<i64> {
        let x = price / self.tick;
        let r = x.round();
        if (x - r).abs() > 1e-6 {
            return Err(format!("price {price} is not on the tick {}", self.tick));
        }
        Ok(r as i64)
    }
    fn count(&mut self, key: &str) {
        *self.stats.entry(key.into()).or_default() += 1;
    }
    fn stamp(&mut self, t: Option<u64>) -> u64 {
        if let Some(t) = t {
            self.clock = self.clock.max(t);
        }
        self.clock
    }
    fn new_uid(&mut self, uid: &Option<String>) -> bool {
        let Some(u) = uid else {
            return true;
        };
        if !self.uids.insert(u.clone()) {
            return false;
        }
        self.uid_order.push_back(u.clone());
        if self.uid_order.len() > 500_000
            && let Some(old) = self.uid_order.pop_front()
        {
            self.uids.remove(&old);
        }
        true
    }
    /// Events of one recording line (several for a trade snapshot).
    pub fn line(&mut self, text: &str) -> Result<Vec<Stamped>> {
        if text.trim().is_empty() {
            return Ok(vec![]);
        }
        // Cheap filter: another product's message.
        if let Some(i) = text.find("\"product_id\":\"") {
            let rest = &text.as_bytes()[i + 14..];
            let symbol = self.symbol.as_bytes();
            let ours = rest.starts_with(symbol) && rest.get(symbol.len()) == Some(&b'"');
            if !ours && !text.contains("trade_snapshot") {
                return Ok(vec![]);
            }
        }
        let Ok(line) = serde_json::from_str::<Line>(text) else {
            self.count("unparsable_line");
            return Ok(vec![]);
        };
        let rx = line.w.unwrap_or(0) / 1_000_000;
        let _ = line.c;
        if let Some(marker) = &line.mk {
            let event = match marker.as_str() {
                "connect" | "disconnect" | "clock_jump" | "gap" | "crashed" => {
                    if marker == "disconnect" && text.contains("\"reason\":\"stop\"") {
                        Some(Event::End)
                    } else {
                        Some(Event::Invalid)
                    }
                }
                "resync" if line.s.as_deref() == Some(&self.symbol) => Some(Event::Invalid),
                "end" => Some(Event::End),
                _ => None,
            };
            return Ok(match event {
                Some(e) => {
                    if matches!(e, Event::Invalid | Event::End) {
                        self.valid = false;
                        self.seq = None;
                    }
                    self.count(&format!("marker_{marker}"));
                    let t = self.clock;
                    vec![Stamped { t, rx, event: e }]
                }
                None => vec![],
            });
        }
        let msg = match (line.r, line.rs) {
            (Some(m), _) => m,
            (None, Some(s)) => match serde_json::from_str::<Msg>(&s) {
                Ok(m) => m,
                Err(_) => {
                    self.count("unparsable_message");
                    return Ok(vec![]);
                }
            },
            _ => return Ok(vec![]),
        };
        if msg.event.is_some() {
            return Ok(vec![]);
        }
        let Some(feed) = msg.feed.as_deref() else {
            return Ok(vec![]);
        };
        let ours = msg.product_id.as_deref() == Some(&self.symbol);
        match feed {
            "book" if ours => {
                self.count("deltas");
                if !self.valid {
                    self.count("deltas_skipped");
                    return Ok(vec![]);
                }
                let expected = self.seq.map(|s| s + 1);
                if msg.seq.is_none() || msg.seq != expected {
                    self.valid = false;
                    self.count("gaps");
                    let t = self.stamp(msg.timestamp);
                    return Ok(vec![Stamped {
                        t,
                        rx,
                        event: Event::Invalid,
                    }]);
                }
                self.seq = msg.seq;
                let side = match msg.side.as_deref() {
                    Some("buy") => 1,
                    Some("sell") => -1,
                    _ => return Err("book delta without side".into()),
                };
                let price = self.ticks(msg.price.ok_or("book delta without price")?)?;
                let qty = msg.qty.ok_or("book delta without qty")?;
                let old = self.book.set(side, price, qty);
                let t = self.stamp(msg.timestamp);
                Ok(vec![Stamped {
                    t,
                    rx,
                    event: Event::Delta(side, price, qty, old),
                }])
            }
            "book_snapshot" if ours => {
                self.count("snapshots");
                let mut book = Book::default();
                for (side, levels) in [(1, &msg.bids), (-1, &msg.asks)] {
                    for l in levels.iter().flatten() {
                        if l.qty > 0.0 {
                            let p = self.ticks(l.price)?;
                            book.set(side, p, l.qty);
                        }
                    }
                }
                self.book = book;
                self.valid = true;
                self.seq = msg.seq;
                let t = self.stamp(msg.timestamp);
                Ok(vec![Stamped {
                    t,
                    rx,
                    event: Event::Snapshot,
                }])
            }
            "trade" | "trade_snapshot" => {
                let snapshot = feed == "trade_snapshot";
                let mut rows: Vec<TradeRow> = if snapshot {
                    msg.trades.unwrap_or_default()
                } else if ours {
                    vec![TradeRow {
                        product_id: msg.product_id.clone(),
                        price: msg.price.ok_or("trade without price")?,
                        qty: msg.qty.ok_or("trade without qty")?,
                        side: msg.side.clone(),
                        uid: msg.uid.clone(),
                        seq: msg.seq,
                        time: msg.time,
                        kind: msg.kind.clone(),
                    }]
                } else {
                    vec![]
                };
                if snapshot {
                    rows.retain(|r| {
                        r.product_id.as_deref().or(msg.product_id.as_deref()) == Some(&self.symbol)
                    });
                    rows.sort_by_key(|r| r.seq.unwrap_or(0));
                }
                let mut out = Vec::new();
                for r in rows {
                    if !self.new_uid(&r.uid) {
                        self.count("duplicate_trades");
                        continue;
                    }
                    self.count("trades");
                    let taker = match r.side.as_deref() {
                        Some("buy") => 1,
                        Some("sell") => -1,
                        _ => continue,
                    };
                    let price = self.ticks(r.price)?;
                    let t = self.stamp(r.time);
                    out.push(Stamped {
                        t,
                        rx,
                        event: Event::Trade {
                            price,
                            qty: r.qty,
                            taker,
                            // As l2book.py: an untyped trade counts.
                            book_trade: r
                                .kind
                                .as_deref()
                                .is_none_or(|k| BOOK_TRADE_TYPES.contains(&k)),
                            snapshot,
                        },
                    });
                }
                Ok(out)
            }
            "ticker" if ours => {
                let Some(mark) = msg.mark_price else {
                    return Ok(vec![]);
                };
                // Ticker times do not move the book clock.
                let t = self.clock;
                Ok(vec![Stamped {
                    t,
                    rx,
                    event: Event::Mark(mark / self.tick),
                }])
            }
            _ => Ok(vec![]),
        }
    }
}

/// Conservative queue position of one hypothetical resting order
/// (`QueueEstimate` of `l2book.py`). Times in ms: `t` exchange, `rx`
/// local receive.
#[derive(Debug, Clone)]
pub struct Queue {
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
        Self {
            side,
            price,
            qty,
            t0,
            level,
            ahead: level,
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
        if d < 0.0 {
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
    /// Price tick and lot size of the instrument (Kraken `tickSize`,
    /// `10^-contractValueTradePrecision`).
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
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SamplingReport {
    pub placed: u64,
    pub refused_marketable: u64,
    pub filled: u64,
    pub abandoned: u64,
    pub invalidated: u64,
    pub dropped_horizon: u64,
    pub samples: u64,
    /// Per side and level (`"<side>:<level>"`): exchange ms the live
    /// hypothetical orders rested, and how many of them were filled. Their
    /// ratio is the replayed fill intensity under the queue estimate.
    pub rest_ms: BTreeMap<String, u64>,
    pub fills: BTreeMap<String, u64>,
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
    mid0: f64,
    mid_fill: f64,
    from_placement: Vec<Option<f64>>,
    from_fill: Vec<Option<f64>>,
}

/// Cell of a quote decided now (side, level against own touch).
fn cell(book: &Book, side: i8, level: i64, bins: &Bins) -> Option<(CellKey, i64)> {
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
/// Replays `reader` and emits one [`Sample`] per filled hypothetical order
/// whose every horizon could be marked.
pub fn sample(
    reader: impl std::io::BufRead,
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
    let mut replay = Replay::new(&options.symbol, options.tick)?;
    let mut mids = Mids::new(longest + 10_000);
    let mut report = SamplingReport::default();
    let mut pending: Vec<Pending> = Vec::new();
    let mut live: Vec<Live> = Vec::new();
    let mut markouts: VecDeque<Markout> = VecDeque::new();
    let mut samples = Vec::new();
    let mut next_sample: Option<u64> = None;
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
                    }
                }
            }
            let complete = m.from_fill.iter().all(Option::is_some);
            let expired = now >= m.fill_t + longest;
            if complete || expired || end {
                let m = markouts.remove(i).expect("index in range");
                if complete {
                    samples.push(Sample {
                        key: m.key,
                        time_ns: m.placed_t * 1_000_000,
                        from_placement_bp: m.from_placement.into_iter().flatten().collect(),
                        from_fill_bp: m.from_fill.into_iter().flatten().collect(),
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
    for line in reader.lines() {
        let line = line.map_err(|e| e.to_string())?;
        for e in replay.line(&line)? {
            if matches!(e.event, Event::Mark(_)) {
                continue;
            }
            // Markers before the first stamped message carry no time.
            if e.t > 0 {
                report.first_t_ms.get_or_insert(e.t);
                report.last_t_ms = Some(e.t);
            }
            let valid = replay.valid;
            if matches!(e.event, Event::Invalid | Event::End) {
                // The level is unknown: every live estimate stops.
                report.invalidated += (live.len() + pending.len()) as u64;
                for l in &live {
                    rested(&mut report, &l.key, e.t - l.queue.t0.min(e.t), false);
                }
                live.clear();
                pending.clear();
                mids.push(e.t, None);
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
                            mid0: l.mid0,
                            mid_fill,
                            from_placement: vec![None; horizons_ms.len()],
                            from_fill: vec![None; horizons_ms.len()],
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
            let mid = if valid { replay.book.mid() } else { None };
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
                let bid = replay.book.best_bid().map_or(i64::MIN, |b| b.0);
                let ask = replay.book.best_ask().map_or(i64::MAX, |a| a.0);
                if (p.side > 0 && price >= ask) || (p.side < 0 && price <= bid) {
                    report.refused_marketable += 1;
                    continue;
                }
                report.placed += 1;
                live.push(Live {
                    queue: Queue::new(
                        p.side,
                        price,
                        qty,
                        e.t,
                        replay.book.quantity(p.side, price),
                        options.match_ms,
                    ),
                    key: p.key,
                    mid0: p.mid0,
                });
            }
            // New decisions on the sampling grid.
            let due = next_sample.is_none_or(|n| e.t >= n);
            if due && let Some(mid0) = mid {
                next_sample = Some(e.t - e.t % options.interval_ms + options.interval_ms);
                for side in [1i8, -1] {
                    for &level in &options.levels {
                        if let Some((key, price)) = cell(&replay.book, side, level, &options.bins) {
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
    report.replay = replay.stats;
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
    pub calibration_from_placement: mm_core::joint::adverse_selection::Calibration,
    pub calibration_from_fill: mm_core::joint::adverse_selection::Calibration,
    pub caveats: Vec<String>,
}
pub const ESTIMATE_FORMAT: &str = "adverse-selection-v1";

/// Samples a recording and estimates both tables with their held-out
/// calibration. `input` describes the bytes read (path, size, sha256).
pub fn estimate(
    reader: impl std::io::BufRead,
    plan: &EstimatePlan,
) -> Result<(Estimate, Vec<Sample>)> {
    use mm_core::joint::adverse_selection::{self as a, Measure};
    plan.options.validate()?;
    if plan.options.horizons_s != plan.sampling.horizons_s {
        return Err("estimate horizons differ from the sampling horizons".into());
    }
    let (samples, report) = sample(reader, &plan.sampling)?;
    let plan_bytes = serde_json::to_vec(plan).map_err(|e| e.to_string())?;
    let estimate = Estimate {
        format: ESTIMATE_FORMAT.into(),
        inputs: vec![],
        plan_sha256: sha256_hex(&plan_bytes),
        plan: plan.clone(),
        sampling: report,
        from_placement: a::table(&samples, Measure::FromPlacement, &plan.options)?,
        from_fill: a::table(&samples, Measure::FromFill, &plan.options)?,
        calibration_from_placement: a::calibrate(&samples, Measure::FromPlacement, &plan.options)?,
        calibration_from_fill: a::calibrate(&samples, Measure::FromFill, &plan.options)?,
        caveats: vec![
            "Hypothetical orders on a public replay under the conservative queue estimate of tools/market-census/l2book.py: no own queue position, no market impact, no own toxicity (audit D2).".into(),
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
        &sha256_hex(bytes),
    )
}
pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let digest: [u8; 32] = Sha256::digest(bytes).into();
    mm_core::journal::hex(&digest)
}

/// How often a release's flat-book decision posts on a replay (audit A8):
/// every `interval_ms` of exchange time with a valid book and a mark, the
/// release's initial mode and coordinates with the bid and mark replaced
/// by the replayed best bid and official mark are decided at the value
/// function's start time, with the release's paired gate (twice the error
/// budget) and, for comparison, with no error margin. Not a session: no
/// account, no own order, no batch timing; the value function's time axis
/// is not aligned to the replay clock (each decision starts a fresh
/// horizon).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DecisionReport {
    pub decisions: u64,
    pub posts: u64,
    pub posts_without_error_margin: u64,
    pub unsupported: u64,
    pub epsilon_a: Option<f64>,
    /// Largest advantage of `post` over the baseline seen without margin.
    pub largest_post_advantage: Option<f64>,
    pub first_t_ms: Option<u64>,
    pub last_t_ms: Option<u64>,
}
pub fn release_decisions(
    reader: impl std::io::BufRead,
    symbol: &str,
    tick: f64,
    release: &mm_core::contracts::ModelRelease,
    bid_axis: usize,
    mark_axis: usize,
    interval_ms: u64,
) -> Result<DecisionReport> {
    use mm_core::joint::qvi::{Choice, Gate};
    let artifact = &release.artifact;
    let value = &artifact.value;
    let start = value.slices.last().ok_or("empty value function")?.time;
    let maximum_step = artifact.maximum_review_seconds;
    let epsilon = value.error.paired_difference_bound();
    let adds = |id: &str| -> mm_core::Result<bool> {
        Ok(id != artifact.baseline_action && id != "cancel")
    };
    let gate = Gate {
        baseline: &artifact.baseline_action,
        epsilon_difference: epsilon,
        increases_risk: &adds,
    };
    let open = Gate {
        baseline: &artifact.baseline_action,
        epsilon_difference: Some(0.0),
        increases_risk: &adds,
    };
    let mut replay = Replay::new(symbol, tick)?;
    let mut report = DecisionReport {
        epsilon_a: epsilon,
        ..Default::default()
    };
    let mut mark: Option<f64> = None;
    let mut next: Option<u64> = None;
    for line in reader.lines() {
        let line = line.map_err(|e| e.to_string())?;
        for e in replay.line(&line)? {
            if let Event::Mark(m) = e.event {
                mark = Some(m);
            }
            if matches!(e.event, Event::Invalid | Event::End) {
                mark = None;
                continue;
            }
            if !replay.valid || next.is_some_and(|n| e.t < n) || e.t == 0 {
                continue;
            }
            let (Some((bid, _)), Some(m)) = (replay.book.best_bid(), mark) else {
                continue;
            };
            next = Some(e.t - e.t % interval_ms + interval_ms);
            report.first_t_ms.get_or_insert(e.t);
            report.last_t_ms = Some(e.t);
            let mut state = release.initial.clone();
            state.coordinates[bid_axis] = bid as f64;
            state.coordinates[mark_axis] = m;
            report.decisions += 1;
            let decided = value.decide(&artifact.model, start, &state, maximum_step, &gate);
            let free = value.decide(&artifact.model, start, &state, maximum_step, &open);
            match (decided, free) {
                (Ok(d), Ok(f)) => {
                    if matches!(&d.choice, Choice::Intervene(id) if id == "post") {
                        report.posts += 1;
                    }
                    if matches!(&f.choice, Choice::Intervene(id) if id == "post") {
                        report.posts_without_error_margin += 1;
                        if let Some(a) = f.advantage {
                            report.largest_post_advantage =
                                Some(report.largest_post_advantage.map_or(a, |x: f64| x.max(a)));
                        }
                    }
                }
                _ => report.unsupported += 1,
            }
        }
    }
    Ok(report)
}

// ---------------------------------------------------------------------------
// Paired baselines on one replay (audit A7).

/// Quoting rule of one replayed strategy. All quote one order of
/// `order_lots` per side at most, within `maximum_inventory_lots`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Strategy {
    /// Never quotes.
    NoTrade,
    /// Joins both touches whenever inventory allows.
    FixedSpread,
    /// Joins the touch on the side that reduces inventory; the side that
    /// adds to it is quoted `inventory_skew_ticks` per order of inventory
    /// behind its touch.
    InventorySensitive,
    /// The fixed-spread rule filtered by the kernel's admission gate
    /// ([`mm_core::joint::adverse_selection::admit_passive_quote`]) with
    /// the given fee and adverse selection table: a side is quoted only
    /// while the gate admits it. Not the released model's decision.
    Gated,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairedOptions {
    pub symbol: String,
    pub tick: f64,
    pub lot: f64,
    pub order_lots: f64,
    pub maximum_inventory_lots: f64,
    pub inventory_skew_ticks: i64,
    pub match_ms: u64,
    pub latency_ms: u64,
    /// One cost basis for every strategy.
    pub maker_fee_millibp: i64,
    /// Cost of closing the final inventory, per leg, besides half the spread.
    pub taker_fee_millibp: i64,
    pub gate_margin_millibp: i64,
    /// Accounting block for the paired differences and the bootstrap.
    pub block_ms: u64,
    pub bootstrap: usize,
    pub seed: u64,
    /// Markout horizon of the per-fill net value.
    pub markout_s: f64,
    /// Exchange time window (ms) the strategies quote in; outside it they
    /// only keep marking.
    #[serde(default)]
    pub from_ms: Option<u64>,
    #[serde(default)]
    pub until_ms: Option<u64>,
}

#[derive(Debug, Clone)]
struct Resting {
    price: i64,
    /// `None` while the post is in flight (activates at decided + latency).
    queue: Option<Queue>,
    decided: u64,
    /// Cancel decided: takes effect at this time.
    cancel_at: Option<u64>,
}
#[derive(Debug, Clone, Default)]
struct Book2 {
    bid: Option<Resting>,
    ask: Option<Resting>,
}
#[derive(Debug, Clone)]
struct Fill {
    t: u64,
    side: i8,
    price: i64,
}
#[derive(Debug, Clone)]
struct Run {
    strategy: Strategy,
    orders: Book2,
    /// Lots.
    inventory: f64,
    /// Quote currency (price unit x base quantity), fees included.
    cash: f64,
    fees: f64,
    fills: Vec<Fill>,
    posts: u64,
    refused_marketable: u64,
    gate_refusals: u64,
    /// Marked wealth at the end of each block.
    marks: Vec<f64>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StrategyReport {
    pub strategy: Strategy,
    pub posts: u64,
    pub refused_marketable: u64,
    /// Events at which the gate withheld a side (an evaluation count, not
    /// a count of distinct quotes).
    pub gate_refusals: u64,
    pub fills: usize,
    pub buys: usize,
    pub sells: usize,
    pub final_inventory_lots: f64,
    /// Marked to the last mid, fees paid; quote currency.
    pub marked_wealth: f64,
    pub fees: f64,
    /// Marked wealth less closing the final inventory at half the spread
    /// plus the taker fee.
    pub wealth_after_exit: f64,
    /// Mean per-fill value at the markout horizon net of the maker fee, bp
    /// of the fill price, with its time-block standard error.
    pub per_fill_net_bp: Option<f64>,
    pub per_fill_net_se_bp: Option<f64>,
    pub per_fill_marked: usize,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairedDifference {
    pub strategy: Strategy,
    pub baseline: Strategy,
    pub blocks: usize,
    /// Mean per-block wealth difference (strategy - baseline), quote
    /// currency per block, with the 2.5 % / 97.5 % block bootstrap bounds.
    pub mean_per_block: f64,
    pub bootstrap_95: Option<(f64, f64)>,
    /// Sum over the replayed window (not extrapolated to any other span).
    pub total: f64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairedReport {
    pub window_ms: (u64, u64),
    pub blocks: usize,
    pub block_ms: u64,
    pub strategies: Vec<StrategyReport>,
    pub paired: Vec<PairedDifference>,
    pub replay: BTreeMap<String, u64>,
    pub caveats: Vec<String>,
}

impl Run {
    fn new(strategy: Strategy) -> Self {
        Self {
            strategy,
            orders: Book2::default(),
            inventory: 0.0,
            cash: 0.0,
            fees: 0.0,
            fills: vec![],
            posts: 0,
            refused_marketable: 0,
            gate_refusals: 0,
            marks: vec![],
        }
    }
    fn slot(&mut self, side: i8) -> &mut Option<Resting> {
        if side > 0 {
            &mut self.orders.bid
        } else {
            &mut self.orders.ask
        }
    }
}

/// Deterministic generator for the bootstrap (splitmix64).
struct SplitMix(u64);
impl SplitMix {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}
/// 2.5 % and 97.5 % quantiles of the mean of `values` resampled with
/// replacement (`values` are block totals, so this is a block bootstrap).
pub fn bootstrap_mean_95(values: &[f64], resamples: usize, seed: u64) -> Option<(f64, f64)> {
    if values.len() < 2 || resamples < 40 {
        return None;
    }
    let mut rng = SplitMix(seed);
    let mut means: Vec<f64> = (0..resamples)
        .map(|_| {
            (0..values.len())
                .map(|_| values[rng.below(values.len())])
                .sum::<f64>()
                / values.len() as f64
        })
        .collect();
    means.sort_by(f64::total_cmp);
    let q = |p: f64| means[((resamples - 1) as f64 * p).round() as usize];
    Some((q(0.025), q(0.975)))
}

/// Replays `reader` once and runs every strategy on the same events, with
/// one cost basis. `gate` is required for [`Strategy::Gated`].
pub fn paired(
    reader: impl std::io::BufRead,
    options: &PairedOptions,
    strategies: &[Strategy],
    gate: Option<&mm_core::joint::adverse_selection::GateTable>,
) -> Result<PairedReport> {
    if options.block_ms == 0
        || options.order_lots <= 0.0
        || options.lot <= 0.0
        || options.maximum_inventory_lots < options.order_lots
        || options.markout_s.is_nan()
        || options.markout_s <= 0.0
        || strategies.is_empty()
    {
        return Err("invalid paired baseline options".into());
    }
    if strategies.contains(&Strategy::Gated) && gate.is_none() {
        return Err("the gated strategy needs an adverse selection table".into());
    }
    let markout_ms = (options.markout_s * 1_000.0).round() as u64;
    let mut replay = Replay::new(&options.symbol, options.tick)?;
    let mut mids = Mids::new(u64::MAX / 4);
    let mut runs: Vec<Run> = strategies.iter().map(|s| Run::new(*s)).collect();
    let qty = options.order_lots * options.lot;
    let mut first: Option<u64> = None;
    let mut last_t = 0;
    let mut last_mid: Option<f64> = None;
    let mut block_end: Option<u64> = None;
    let mut blocks = 0usize;
    let in_window =
        |t: u64| options.from_ms.is_none_or(|f| t >= f) && options.until_ms.is_none_or(|u| t < u);
    let mark = |run: &Run, mid: f64| run.cash + run.inventory * options.lot * mid * options.tick;
    for line in reader.lines() {
        let line = line.map_err(|e| e.to_string())?;
        for e in replay.line(&line)? {
            if matches!(e.event, Event::Mark(_)) {
                continue;
            }
            let t = e.t;
            last_t = t;
            if first.is_none() && replay.valid && in_window(t) {
                first = Some(t);
                block_end = Some(t + options.block_ms);
            }
            // Blocks close on the last mid before their end.
            while let (Some(end), Some(mid)) = (block_end, last_mid) {
                if t < end {
                    break;
                }
                for run in &mut runs {
                    let w = mark(run, mid);
                    run.marks.push(w);
                }
                blocks += 1;
                block_end = Some(end + options.block_ms);
                if !in_window(end) {
                    block_end = None;
                }
            }
            if matches!(e.event, Event::Invalid | Event::End) {
                // Unknown book: every order is assumed cancelled at once
                // (optimistic for the strategies: no fill while blind).
                for run in &mut runs {
                    run.orders = Book2::default();
                }
                mids.push(t, None);
                continue;
            }
            for run in &mut runs {
                for side in [1i8, -1] {
                    let slot = run.slot(side);
                    let Some(order) = slot else {
                        continue;
                    };
                    if let Some(q) = &mut order.queue {
                        let f = q.feed(&e);
                        if f > 0.0 {
                            let price = order.price;
                            let lots = f / options.lot;
                            let done = q.done();
                            if done {
                                *slot = None;
                            }
                            let notional = f * price as f64 * options.tick;
                            let fee = notional * options.maker_fee_millibp as f64 / 1e7;
                            run.cash -= f64::from(side) * notional + fee;
                            run.fees += fee;
                            run.inventory += f64::from(side) * lots;
                            run.fills.push(Fill { t, side, price });
                            continue;
                        }
                    }
                    if order.cancel_at.is_some_and(|c| t >= c) {
                        *slot = None;
                    }
                }
            }
            let mid = if replay.valid {
                replay.book.mid()
            } else {
                None
            };
            mids.push(t, mid);
            if mid.is_some() {
                last_mid = mid;
            }
            if !replay.valid {
                continue;
            }
            let (Some((bid, bq)), Some((ask, aq))) =
                (replay.book.best_bid(), replay.book.best_ask())
            else {
                continue;
            };
            let quoting = in_window(t);
            for run in &mut runs {
                // Activate posts in flight.
                for side in [1i8, -1] {
                    let slot = run.slot(side);
                    if let Some(order) = slot
                        && order.queue.is_none()
                        && t >= order.decided + options.latency_ms
                    {
                        if (side > 0 && order.price >= ask) || (side < 0 && order.price <= bid) {
                            *slot = None;
                            run.refused_marketable += 1;
                        } else {
                            order.queue = Some(Queue::new(
                                side,
                                order.price,
                                qty,
                                t,
                                replay.book.quantity(side, order.price),
                                options.match_ms,
                            ));
                        }
                    }
                }
                // Desired quotes.
                let inventory = run.inventory;
                let orders_of_inventory = (inventory / options.order_lots).round() as i64;
                let room = |side: i8| {
                    let after = inventory + f64::from(side) * options.order_lots;
                    after.abs() <= options.maximum_inventory_lots + 1e-9
                };
                let mut desired = |side: i8| -> Option<i64> {
                    if !quoting || !room(side) {
                        return None;
                    }
                    let touch = if side > 0 { bid } else { ask };
                    match run.strategy {
                        Strategy::NoTrade => None,
                        Strategy::FixedSpread => Some(touch),
                        Strategy::InventorySensitive => {
                            let adding = i64::from(side) * orders_of_inventory > 0;
                            let behind = if adding {
                                options.inventory_skew_ticks * orders_of_inventory.abs()
                            } else {
                                0
                            };
                            Some(touch - i64::from(side) * behind)
                        }
                        Strategy::Gated => {
                            let lots = |q: f64| (q / options.lot).round() as i128;
                            let admitted = mm_core::joint::adverse_selection::admit_passive_quote(
                                options.maker_fee_millibp,
                                options.gate_margin_millibp,
                                gate,
                                i64::from(side),
                                i128::from(touch),
                                1,
                                (i128::from(bid), lots(bq)),
                                (i128::from(ask), lots(aq)),
                            );
                            if admitted.is_ok() {
                                Some(touch)
                            } else {
                                run.gate_refusals += 1;
                                None
                            }
                        }
                    }
                };
                let wants = [(1i8, desired(1)), (-1i8, desired(-1))];
                for (side, want) in wants {
                    let slot = run.slot(side);
                    match (slot.as_mut(), want) {
                        (Some(order), want) if want != Some(order.price) => {
                            if order.cancel_at.is_none() {
                                order.cancel_at = Some(t + options.latency_ms);
                            }
                        }
                        (None, Some(price)) => {
                            *slot = Some(Resting {
                                price,
                                queue: None,
                                decided: t,
                                cancel_at: None,
                            });
                            run.posts += 1;
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    let first = first.ok_or("no valid book in the replay window")?;
    let final_mid = last_mid.ok_or("no mid in the replay")?;
    // The last, partial block closes at the end of the replay.
    if block_end.is_some() {
        for run in &mut runs {
            let w = mark(run, final_mid);
            run.marks.push(w);
        }
        blocks += 1;
    }
    let touch_half_spread = |b: &Book| {
        b.best_bid()
            .zip(b.best_ask())
            .map(|((b, _), (a, _))| (a - b) as f64 / 2.0)
            .unwrap_or(0.0)
    };
    let half = touch_half_spread(&replay.book);
    let markout = |run: &Run| -> (Option<f64>, Option<f64>, usize) {
        let mut values = Vec::new();
        let mut blocks_of = Vec::new();
        for f in &run.fills {
            if let Some(mid) = mids.at(f.t + markout_ms)
                && f.t + markout_ms <= last_t
            {
                let v = f64::from(f.side) * (mid - f.price as f64) / f.price as f64 * 1e4
                    - options.maker_fee_millibp as f64 / 1_000.0;
                values.push(v);
                blocks_of.push(f.t / options.block_ms);
            }
        }
        if values.is_empty() {
            return (None, None, 0);
        }
        let m = values.iter().sum::<f64>() / values.len() as f64;
        let se = mm_core::joint::adverse_selection::block_standard_error(&values, &blocks_of);
        (Some(m), se, values.len())
    };
    let strategies_report: Vec<StrategyReport> = runs
        .iter()
        .map(|run| {
            let marked = mark(run, final_mid);
            let exit_notional = run.inventory.abs() * options.lot * final_mid * options.tick;
            let exit = run.inventory.abs() * options.lot * half * options.tick
                + exit_notional * options.taker_fee_millibp as f64 / 1e7;
            let (net, se, n) = markout(run);
            StrategyReport {
                strategy: run.strategy,
                posts: run.posts,
                refused_marketable: run.refused_marketable,
                gate_refusals: run.gate_refusals,
                fills: run.fills.len(),
                buys: run.fills.iter().filter(|f| f.side > 0).count(),
                sells: run.fills.iter().filter(|f| f.side < 0).count(),
                final_inventory_lots: run.inventory,
                marked_wealth: marked,
                fees: run.fees,
                wealth_after_exit: marked - exit,
                per_fill_net_bp: net,
                per_fill_net_se_bp: se,
                per_fill_marked: n,
            }
        })
        .collect();
    // Per-block increments of the marked wealth.
    let increments = |run: &Run| -> Vec<f64> {
        let mut previous = 0.0;
        run.marks
            .iter()
            .map(|w| {
                let d = w - previous;
                previous = *w;
                d
            })
            .collect()
    };
    let mut paired = Vec::new();
    for (i, a) in runs.iter().enumerate() {
        for b in runs.iter().take(i) {
            let (da, db) = (increments(a), increments(b));
            let d: Vec<f64> = da.iter().zip(&db).map(|(x, y)| x - y).collect();
            if d.is_empty() {
                continue;
            }
            paired.push(PairedDifference {
                strategy: a.strategy,
                baseline: b.strategy,
                blocks: d.len(),
                mean_per_block: d.iter().sum::<f64>() / d.len() as f64,
                bootstrap_95: bootstrap_mean_95(&d, options.bootstrap, options.seed),
                total: d.iter().sum(),
            });
        }
    }
    Ok(PairedReport {
        window_ms: (first, last_t),
        blocks,
        block_ms: options.block_ms,
        strategies: strategies_report,
        paired,
        replay: replay.stats,
        caveats: vec![
            "Upper bound: the hypothetical orders are not in the replayed queue and have no market impact; our own queue position, toxicity and impact are unknown (audit D2).".into(),
            "Fills follow the conservative queue estimate of tools/market-census/l2book.py; a post is live only after latency_ms and a cancel takes latency_ms.".into(),
            "Totals cover the replayed window only; no per-day or annual figure is implied.".into(),
            "Replay or synthetic results are not production evidence; not verified against a live venue.".into(),
            "Gated is the fixed-spread rule filtered by the kernel admission gate, not the released model's decision.".into(),
        ],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use mm_core::joint::adverse_selection::{GateBins, GateCell, GateTable};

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

    const S: &str = "PF_XBTUSD";
    fn line(msg: serde_json::Value, w_ms: u64) -> String {
        serde_json::json!({"c": 1, "w": w_ms * 1_000_000, "m": w_ms * 1_000_000, "r": msg})
            .to_string()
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

    #[test]
    fn the_replay_rebuilds_the_book_and_invalidates_on_gaps_and_foreign_products() {
        let mut r = Replay::new(S, 0.5).unwrap();
        assert!(
            r.line(&line(snap(10, &[(100.0, 5.0)], &[(101.0, 4.0)], 1000), 1))
                .unwrap()[0]
                .event
                == Event::Snapshot
        );
        assert_eq!(r.book.mid(), Some(201.0));
        let e = r
            .line(&line(delta(11, "buy", 100.5, 2.0, 1001), 2))
            .unwrap();
        assert_eq!(e[0].event, Event::Delta(1, 201, 2.0, 0.0));
        // Another product is ignored.
        let other = serde_json::json!({"feed": "book", "product_id": "PF_ETHUSD", "side": "buy",
            "seq": 99, "price": 1.0, "qty": 1.0, "timestamp": 1});
        assert!(r.line(&line(other, 3)).unwrap().is_empty());
        // A duplicate trade uid is dropped.
        assert_eq!(
            r.line(&line(trade(1, "sell", 100.5, 1.0, 1002), 4))
                .unwrap()
                .len(),
            1
        );
        assert!(
            r.line(&line(trade(1, "sell", 100.5, 1.0, 1002), 4))
                .unwrap()
                .is_empty()
        );
        // A sequence gap invalidates the book until the next snapshot.
        let e = r
            .line(&line(delta(13, "sell", 101.0, 0.0, 1003), 5))
            .unwrap();
        assert_eq!(e[0].event, Event::Invalid);
        assert!(!r.valid);
        assert!(
            r.line(&line(delta(14, "sell", 101.0, 0.0, 1004), 6))
                .unwrap()
                .is_empty()
        );
        // Off-tick prices are refused, not rounded.
        let mut r = Replay::new(S, 1.0).unwrap();
        assert!(
            r.line(&line(snap(1, &[(100.5, 1.0)], &[(102.0, 1.0)], 1), 1))
                .is_err()
        );
    }

    fn bins() -> Bins {
        Bins {
            imbalance_permille: vec![-200, 200],
            spread_cap: 2,
            volume_lots: vec![5.0],
            reference_bp: vec![],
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
        }
    }

    // A join bid behind 2 lots, filled when 3 lots trade at the bid; the
    // mid then drops: an adverse markout from the admission mid of
    // -1 tick / 100.5 and from the fill mid as well.
    #[test]
    fn a_filled_hypothetical_order_yields_its_markouts() {
        let lines = [
            line(snap(1, &[(100.0, 2.0)], &[(101.0, 2.0)], 1_000), 1_000),
            line(delta(2, "buy", 100.0, 2.0, 1_100), 1_100),
            line(trade(1, "sell", 100.0, 3.0, 1_200), 1_200),
            line(delta(3, "buy", 100.0, 0.0, 1_201), 1_201),
            line(delta(4, "buy", 99.0, 4.0, 1_202), 1_202),
            line(delta(5, "sell", 100.0, 1.0, 1_203), 1_203),
            line(delta(6, "sell", 101.0, 0.0, 1_204), 1_204),
            line(delta(7, "buy", 98.0, 1.0, 3_500), 3_500),
        ];
        let text = lines.join("\n");
        let (samples, report) = sample(std::io::Cursor::new(text), &sampling()).unwrap();
        assert_eq!(report.filled, 1, "{report:?}");
        assert_eq!(samples.len(), 1, "{report:?}");
        let s = &samples[0];
        assert_eq!(s.key.side, 1);
        assert_eq!(s.key.level_ticks, 0);
        assert_eq!(s.key.spread_ticks, 1);
        assert_eq!(s.key.imbalance_bin, 1);
        assert_eq!(s.key.volume_bin, Some(0));
        // Live from 1100 to the fill at 1200: one fill in 0.1 s.
        assert_eq!(report.rest_ms["1:0"], 100);
        assert_eq!(fill_intensity(&report, 1, 0), Some(10.0));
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
            line(snap(1, &[(100.0, 2.0)], &[(101.0, 2.0)], 1_000), 1_000),
            line(delta(2, "sell", 102.0, 2.0, 1_100), 1_100),
            line(delta(3, "sell", 101.0, 0.0, 1_110), 1_110),
            line(delta(4, "buy", 101.0, 1.0, 1_120), 1_120),
            line(delta(5, "buy", 99.0, 1.0, 1_600), 1_600),
        ];
        let mut options = sampling();
        options.latency_ms = 500;
        let (_, report) = sample(std::io::Cursor::new(lines.join("\n")), &options).unwrap();
        // The ask joined at 101 at 1000 is through the 101 bid at 1500.
        assert_eq!(report.refused_marketable, 1, "{report:?}");
        // The bid joined at 100 is still behind the touch and is placed.
        assert_eq!(report.placed, 1, "{report:?}");
    }

    fn gate(lower_millibp: i64) -> GateTable {
        GateTable {
            estimate_sha256: "ab".repeat(32),
            bins: GateBins {
                imbalance_permille: vec![],
                spread_cap: 1,
            },
            cells: [1, -1]
                .map(|side| GateCell {
                    side,
                    level_ticks: 0,
                    spread_ticks: 1,
                    imbalance_bin: 0,
                    lower_millibp,
                })
                .to_vec(),
        }
    }
    fn paired_options() -> PairedOptions {
        PairedOptions {
            symbol: S.into(),
            tick: 1.0,
            lot: 1.0,
            order_lots: 1.0,
            maximum_inventory_lots: 1.0,
            inventory_skew_ticks: 1,
            match_ms: 2_000,
            latency_ms: 0,
            maker_fee_millibp: 2_000,
            taker_fee_millibp: 5_000,
            gate_margin_millibp: 100,
            block_ms: 1_000,
            bootstrap: 200,
            seed: 1,
            markout_s: 1.0,
            from_ms: None,
            until_ms: None,
        }
    }

    // The same events for every strategy: the fixed-spread bid fills and
    // the mid then drops (an adverse fill); the gated rule with the Kraken
    // baseline cell (-2.43 bp, fee 2 bp) never quotes and so never loses;
    // no-trade is flat.
    #[test]
    fn strategies_are_paired_on_the_same_replay_with_one_cost_basis() {
        let mut lines = vec![line(
            snap(1, &[(10_000.0, 2.0)], &[(10_001.0, 2.0)], 1_000),
            1_000,
        )];
        // Posts decided at the snapshot go live at the next event.
        lines.push(line(delta(2, "buy", 10_000.0, 2.0, 1_100), 1_100));
        lines.push(line(trade(1, "sell", 10_000.0, 3.0, 1_500), 1_500));
        lines.push(line(delta(3, "buy", 10_000.0, 0.0, 1_501), 1_501));
        lines.push(line(delta(4, "buy", 9_990.0, 5.0, 1_502), 1_502));
        lines.push(line(delta(5, "sell", 9_995.0, 5.0, 1_503), 1_503));
        for k in 0..6 {
            lines.push(line(
                delta(6 + k, "sell", 9_995.0, 5.0 + k as f64, 2_000 + 500 * k),
                2_000 + 500 * k,
            ));
        }
        let text = lines.join("\n");
        let strategies = [
            Strategy::NoTrade,
            Strategy::FixedSpread,
            Strategy::InventorySensitive,
            Strategy::Gated,
        ];
        let table = gate(-2_430);
        let r = paired(
            std::io::Cursor::new(text.clone()),
            &paired_options(),
            &strategies,
            Some(&table),
        )
        .unwrap();
        let by = |s: Strategy| r.strategies.iter().find(|x| x.strategy == s).unwrap();
        assert_eq!(by(Strategy::NoTrade).fills, 0);
        assert_eq!(by(Strategy::FixedSpread).fills, 1);
        assert!(by(Strategy::FixedSpread).marked_wealth < 0.0);
        assert!(by(Strategy::FixedSpread).per_fill_net_bp.unwrap() < -2.0);
        assert_eq!(by(Strategy::Gated).fills, 0);
        // It quotes only once the touch is wide (11 ticks: 5.5 bp of half
        // spread beat the 4.53 bp of fee, margin and displacement).
        assert!(by(Strategy::Gated).gate_refusals > 0);
        let d = r
            .paired
            .iter()
            .find(|d| d.strategy == Strategy::Gated && d.baseline == Strategy::FixedSpread)
            .unwrap();
        assert!(d.total > 0.0);
        assert!(r.caveats.iter().any(|c| c.contains("Upper bound")));
        // A favourable cell admits the touch, and the gated rule then
        // trades like the fixed-spread one.
        let table = gate(20_000);
        let r = paired(
            std::io::Cursor::new(text),
            &paired_options(),
            &strategies,
            Some(&table),
        )
        .unwrap();
        let by = |s: Strategy| r.strategies.iter().find(|x| x.strategy == s).unwrap();
        assert_eq!(by(Strategy::Gated).fills, by(Strategy::FixedSpread).fills);
    }

    #[test]
    fn the_block_bootstrap_brackets_the_mean() {
        let v: Vec<f64> = (0..100).map(|i| (i % 10) as f64).collect();
        let (lo, hi) = bootstrap_mean_95(&v, 1_000, 7).unwrap();
        assert!(lo < 4.5 && 4.5 < hi && hi - lo < 2.0, "{lo} {hi}");
        assert!(bootstrap_mean_95(&[1.0], 1_000, 7).is_none());
    }
}
