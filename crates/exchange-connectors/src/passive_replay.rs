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
use trading_types::Units;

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
    /// A book-ticker mid of the external reference instrument
    /// ([`ReferencedFeed`]), in its price units, received at `rx`; with the
    /// replayed instrument's own touch mid (ticks) as it stood before the
    /// reference was received. `t` is 0: the consumer maps receive time to
    /// exchange time. The feed's book may already hold the next batch while
    /// this event is handled: consumers read only the fields.
    Reference {
        mid: f64,
        local_mid: Option<f64>,
    },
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

/// A replayed event stream with the book it maintains: a Kraken Futures
/// recording ([`KrakenFeed`]) or a Binance USD-M one ([`BinanceFeed`]).
pub trait Feed {
    /// Events of the next input unit (a recording line or record); `None`
    /// at the end. The book already reflects them.
    fn next_events(&mut self) -> Result<Option<Vec<Stamped>>>;
    fn book(&self) -> &Book;
    fn valid(&self) -> bool;
    fn stats(&self) -> BTreeMap<String, u64>;
}

/// [`Replay`] over the lines of a Kraken Futures recording.
pub struct KrakenFeed<R> {
    lines: std::io::Lines<R>,
    pub replay: Replay,
}
impl<R: std::io::BufRead> KrakenFeed<R> {
    pub fn new(reader: R, symbol: &str, tick: f64) -> Result<Self> {
        Ok(Self {
            lines: reader.lines(),
            replay: Replay::new(symbol, tick)?,
        })
    }
}
impl<R: std::io::BufRead> Feed for KrakenFeed<R> {
    fn next_events(&mut self) -> Result<Option<Vec<Stamped>>> {
        match self.lines.next() {
            None => Ok(None),
            Some(line) => {
                let line = line.map_err(|e| e.to_string())?;
                self.replay.line(&line).map(Some)
            }
        }
    }
    fn book(&self) -> &Book {
        &self.replay.book
    }
    fn valid(&self) -> bool {
        self.replay.valid
    }
    fn stats(&self) -> BTreeMap<String, u64> {
        self.replay.stats.clone()
    }
}

/// A Binance USD-M recording (`bn` and `bnm` files, see
/// [`crate::binance_recording`]) through the production decoder
/// ([`crate::market::MarketAdapter`]: `lastUpdateId`/`U`/`u`/`pu`
/// continuity, canonical `mm_core::facts::Book`). The replay book is a
/// copy of the canonical one in ticks (prices) and base units
/// (quantities), updated from the decoded facts only; every snapshot
/// replaces it with the canonical book.
///
/// Event clock: the venue's transaction time `T` of depth updates,
/// aggregate trades and snapshots, made monotonic (running maximum); mark
/// prices take the clock as it stands. Aggregate trades fill and advance
/// queues by their non-RPI quantity `nq` (RPI orders are not in the
/// visible book; the conservative choice), the total `q` when absent.
pub struct BinanceFeed<P, M> {
    reader: crate::binance_recording::Reader<P, M>,
    adapter: crate::market::MarketAdapter,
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
        let adapter = crate::market::MarketAdapter::new(
            crate::Venue::Binance,
            crate::binance_recording::identity(symbol),
            units.clone(),
            1_000_000,
        )?;
        Ok(Self {
            reader: crate::binance_recording::Reader::new(public, market, symbol),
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
    fn stamp(&mut self, raw: &[u8], key: &str) -> u64 {
        let ms = std::str::from_utf8(raw).ok().and_then(|text| {
            let at = text.find(key)? + key.len();
            let rest = &text[at..];
            let end = rest
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(rest.len());
            rest[..end].parse::<u64>().ok()
        });
        if let Some(ms) = ms {
            self.clock = self.clock.max(ms);
        }
        self.clock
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
        use crate::binance_recording::Record;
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
                            let t = self.stamp(&raw, "\"T\":");
                            self.mirror();
                            out.push(Stamped {
                                t,
                                rx,
                                event: Event::Snapshot,
                            });
                        }
                        mm_core::input::Fact::BookDelta(d) => {
                            self.count("deltas");
                            let t = self.stamp(&raw, "\"T\":");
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
                            let trade = binance_protocol::AggTrade::parse(&raw)?;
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
    /// Price tick and lot size of the instrument (Kraken `tickSize`,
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
    /// The reference signal binned into `reference_bin` (edges
    /// `bins.reference_bp`) at each decision, read from a
    /// [`ReferencedFeed`]; without it (or without a reference stream)
    /// `reference_bin` is absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_signal: Option<ReferenceSignal>,
    /// A local condition of the replayed instrument (own-side touch
    /// quantity change, recent taker flow) at each decision, by receive
    /// time and only from events received before the decision, binned
    /// into `signal_bin` (edges `bins.signal_edges`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_signal: Option<LocalSignal>,
    /// Inventories (base units) whose close by sweeping the recorded book
    /// is measured at every sampling decision with a known official mark
    /// ([`CloseSweep`]): the terminal close table of a release.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub close_quantities: Vec<f64>,
    /// Official mark support `[minimum, maximum]` in ticks of the release
    /// the close table is for. With it, the part of a close sweep the
    /// visible depth does not take is priced at the support edge (a long
    /// sells the rest at the minimum, a short buys it back at the maximum),
    /// never at the mark or the last level seen; without it such a sweep
    /// is only counted as uncovered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub close_support_ticks: Option<[f64; 2]>,
    /// Further order sizes (lots) whose hypothetical orders are replayed
    /// beside the `order_lots` ones, for their fill intensity only
    /// ([`fill_intensity_of`]); their fills give no markout sample.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_order_lots: Vec<f64>,
    /// Order sizes (lots, `order_lots` or one of `extra_order_lots`) whose
    /// join orders also measure a passive exit ([`ExitProbe`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exit_probe_lots: Vec<f64>,
    /// Keep one [`RestRecord`] per join order (level 0) in
    /// `SamplingReport::orders`, for fill intensities by state cell
    /// (`release_template`: book imbalance and trade memory at placement).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub record_orders: bool,
}
/// One hypothetical join order of the replay: when it went live, how long
/// it rested, whether it was filled, and the book imbalance
/// `(bid − ask) / (bid + ask)` of the touch quantities at its decision.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RestRecord {
    pub side: i8,
    /// `None`: an order of `order_lots`; `Some(lots)`: an extra size.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra: Option<f64>,
    pub live_ms: u64,
    /// Receive time (the feed's local clock, ms) when it went live: the
    /// clock of a training export of the same recording.
    pub live_rx_ms: u64,
    pub rest_ms: u64,
    pub filled: bool,
    pub imbalance: Option<f64>,
}

/// The cost of closing `quantity` at once by sweeping the
/// visible book, per lot, in ticks against the official mark: selling a
/// long into the bids costs `mark − average fill price`, buying back a
/// short `average fill price − mark`. Both sides are pooled (the release
/// does not know which side its inventory will be on). A sweep the visible
/// depth does not cover is counted in `uncovered`; with `support_ticks`
/// its rest is priced at the support edge (the worst price inside the
/// release's mark support), otherwise it gives no value and the release
/// template refuses the table.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CloseSweep {
    /// Inventory closed, base units.
    pub quantity: f64,
    pub samples: u64,
    pub uncovered: u64,
    /// The `close_support_ticks` uncovered sweeps were priced at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub support_ticks: Option<[f64; 2]>,
    /// 50 %, 95 %, 99 % quantiles and the largest cost, ticks per lot.
    pub quantiles: Option<(f64, f64, f64, f64)>,
    #[serde(skip)]
    pub(crate) values: Vec<f64>,
}

/// A passive exit of an inventory of `lots` (sampling lots): the join order
/// of the closing side (an ask closes a long, `i = −side`) is posted at the
/// touch; filled, its value per lot against the official mark at the
/// decision is `i · (price − mark0)` ticks; not filled within
/// `maximum_rest_ms`, the inventory is swept then and the value is
/// `i · (sweep price − mark0)` (the taker fee on this share is charged by
/// the release, `CloseCost::taker_share`). Both sides pooled; orders lost
/// to an unknown book are not counted.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExitProbe {
    pub lots: f64,
    pub samples: u64,
    pub filled: u64,
    /// Mean value per lot (ticks; positive: better than the mark) and its
    /// standard error over 300 s blocks.
    pub mean_value_ticks: Option<f64>,
    pub value_se_ticks: Option<f64>,
    /// Mean time to the fill or the timeout, ms.
    pub mean_wait_ms: Option<f64>,
    #[serde(skip)]
    values: Vec<f64>,
    #[serde(skip)]
    blocks: Vec<u64>,
    #[serde(skip)]
    waits: Vec<u64>,
}
impl ExitProbe {
    fn finish(&mut self) {
        let n = self.values.len();
        if n > 0 {
            self.mean_value_ticks = Some(self.values.iter().sum::<f64>() / n as f64);
            self.value_se_ticks =
                mm_core::joint::adverse_selection::block_standard_error(&self.values, &self.blocks);
            self.mean_wait_ms = Some(self.waits.iter().sum::<u64>() as f64 / n as f64);
        }
    }
}
/// Records the exit of the level-0 order `l` of `lots` at `now`, at
/// `price` (its own price when `filled`, else the sweep price), when that
/// size is probed.
fn probe(report: &mut SamplingReport, l: &Live, lots: f64, now: u64, price: f64, filled: bool) {
    if l.key.level_ticks != 0 {
        return;
    }
    let Some(mark0) = l.mark0 else { return };
    let Some(p) = report.exit_probe.iter_mut().find(|p| p.lots == lots) else {
        return;
    };
    let i = -l.queue.side;
    p.samples += 1;
    p.filled += u64::from(filled);
    p.waits.push(now.saturating_sub(l.queue.t0));
    p.values.push(f64::from(i) * (price - mark0));
    p.blocks.push(now / 300_000);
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub close_sweep: Vec<CloseSweep>,
    /// Passive exits measured on the hypothetical join orders of the sizes
    /// in `SamplingOptions::exit_probe_lots` ([`ExitProbe`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exit_probe: Vec<ExitProbe>,
    /// The plan's `lot` (base units per lot), for reading `exit_probe`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lot: Option<f64>,
    /// With `SamplingOptions::record_orders`: every join order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub orders: Vec<RestRecord>,
}

struct Pending {
    /// Decision time: the order activates at decision + latency.
    decided: u64,
    /// Official mark (ticks) at the decision.
    mark0: Option<f64>,
    /// `None`: an order of `order_lots`; `Some(lots)`: of an extra size.
    extra: Option<f64>,
    side: i8,
    /// Fixed at the decision.
    price: i64,
    key: CellKey,
    mid0: f64,
    imbalance: Option<f64>,
}
struct Live {
    mark0: Option<f64>,
    extra: Option<f64>,
    queue: Queue,
    key: CellKey,
    mid0: f64,
    imbalance: Option<f64>,
    rx0: u64,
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
    reference: Option<f64>,
    signal: Option<f64>,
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
            reference_bin: bins.reference_bin(reference),
            hidden: None,
            since_change_bin: bins.since_change_bin(since_change_ms),
            signal_bin: bins.signal_bin(signal),
        },
        price,
    ))
}

/// `record`: the live order's (go-live time, decision imbalance) when the
/// plan records orders.
fn rested(
    report: &mut SamplingReport,
    key: &CellKey,
    extra: Option<f64>,
    ms: u64,
    filled: bool,
    record: Option<(u64, u64, Option<f64>)>,
) {
    let k = size_key(key.side, key.level_ticks, extra);
    *report.rest_ms.entry(k.clone()).or_default() += ms;
    if filled {
        *report.fills.entry(k).or_default() += 1;
    }
    if let Some((live_ms, live_rx_ms, imbalance)) = record
        && key.level_ticks == 0
    {
        report.orders.push(RestRecord {
            side: key.side,
            extra,
            live_ms,
            live_rx_ms,
            rest_ms: ms,
            filled,
            imbalance,
        });
    }
}
fn size_key(side: i8, level: i64, extra: Option<f64>) -> String {
    match extra {
        None => format!("{side}:{level}"),
        Some(lots) => format!("{side}:{level}@{lots}"),
    }
}
/// Replayed fill intensity per second of hypothetical orders of `side` at
/// `level` (fills over rested seconds); `None` without rest time.
pub fn fill_intensity(report: &SamplingReport, side: i8, level: i64) -> Option<f64> {
    fill_intensity_of(report, side, level, None)
}
/// [`fill_intensity`] of the orders of an extra size (`Some(lots)`).
pub fn fill_intensity_of(
    report: &SamplingReport,
    side: i8,
    level: i64,
    extra: Option<f64>,
) -> Option<f64> {
    let k = size_key(side, level, extra);
    let ms = *report.rest_ms.get(&k)?;
    (ms > 0).then(|| *report.fills.get(&k).unwrap_or(&0) as f64 / (ms as f64 / 1_000.0))
}
/// Replays a Kraken Futures recording `reader` and emits one [`Sample`]
/// per filled hypothetical order whose every horizon could be marked.
pub fn sample(
    reader: impl std::io::BufRead,
    options: &SamplingOptions,
) -> Result<(Vec<Sample>, SamplingReport)> {
    let mut feed = KrakenFeed::new(reader, &options.symbol, options.tick)?;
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
    let mut track = ReferenceTrack::default();
    let mut local = LocalTrack::default();
    let mut mark_ticks: Option<f64> = None;
    report.lot = Some(options.lot);
    report.exit_probe = options
        .exit_probe_lots
        .iter()
        .map(|l| ExitProbe {
            lots: *l,
            ..Default::default()
        })
        .collect();
    report.close_sweep = options
        .close_quantities
        .iter()
        .map(|q| CloseSweep {
            quantity: *q,
            support_ticks: options.close_support_ticks,
            ..Default::default()
        })
        .collect();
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
            if let Event::Reference { mid, local_mid } = e.event {
                track.push(e.rx, mid, local_mid.map(|m| m * options.tick));
                continue;
            }
            if let Event::Mark(m) = e.event {
                mark_ticks = Some(m);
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
                    rested(
                        &mut report,
                        &l.key,
                        l.extra,
                        e.t - l.queue.t0.min(e.t),
                        false,
                        options.record_orders.then_some((l.queue.t0, l.rx0, l.imbalance)),
                    );
                }
                live.clear();
                pending.clear();
                mids.push(e.t, None);
                last_change = None;
                last_mid = None;
                mark_ticks = None;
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
                    let lots = l.extra.unwrap_or(options.order_lots);
                    probe(&mut report, &l, lots, e.t, l.queue.price as f64, true);
                    rested(
                        &mut report,
                        &l.key,
                        l.extra,
                        e.t - l.queue.t0.min(e.t),
                        true,
                        options.record_orders.then_some((l.queue.t0, l.rx0, l.imbalance)),
                    );
                    if l.extra.is_some() {
                        continue;
                    }
                    report.filled += 1;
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
                    // Timed out: the exit falls back to sweeping the book.
                    let lots = l.extra.unwrap_or(options.order_lots);
                    if let Some((price, _)) = sweep(feed.book(), -l.queue.side, lots * options.lot)
                    {
                        probe(&mut report, &l, lots, e.t, price, false);
                    }
                    rested(
                        &mut report,
                        &l.key,
                        l.extra,
                        e.t - l.queue.t0.min(e.t),
                        false,
                        options.record_orders.then_some((l.queue.t0, l.rx0, l.imbalance)),
                    );
                    report.abandoned += u64::from(l.extra.is_none());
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
            if let Event::Trade {
                qty: q,
                taker,
                snapshot: false,
                ..
            } = e.event
            {
                local.trade(e.rx, taker, q);
            }
            if valid {
                local.touch(e.rx, feed.book());
            } else {
                local.clear_touch();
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
                    report.refused_marketable += u64::from(p.extra.is_none());
                    continue;
                }
                let level = book.quantity(p.side, price);
                if p.extra.is_none() {
                    report.placed += 1;
                    let lk = format!("{}:{}", p.key.side, p.key.level_ticks);
                    *report.level_quantity_sum.entry(lk.clone()).or_default() += level;
                    *report.level_quantity_count.entry(lk).or_default() += 1;
                }
                live.push(Live {
                    mark0: p.mark0,
                    extra: p.extra,
                    queue: Queue::with_model(
                        options.queue,
                        p.side,
                        price,
                        p.extra.map_or(qty, |lots| lots * options.lot),
                        e.t,
                        level,
                        options.match_ms,
                    ),
                    key: p.key,
                    mid0: p.mid0,
                    imbalance: p.imbalance,
                    rx0: e.rx,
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
                let reference = options
                    .reference_signal
                    .and_then(|s| track.signal(s, e.rx, Some(mid0 * options.tick)));
                if let Some(mark) = mark_ticks {
                    for close in &mut report.close_sweep {
                        for side in [1i8, -1] {
                            // `side` is the inventory's sign: a long sells.
                            let (price, covered) =
                                close_sweep(feed.book(), side, close.quantity, close.support_ticks);
                            close.samples += 1;
                            close.uncovered += u64::from(!covered);
                            if let Some(price) = price {
                                close.values.push(f64::from(side) * (mark - price));
                            }
                        }
                    }
                }
                let imbalance = match (feed.book().best_bid(), feed.book().best_ask()) {
                    (Some((_, b)), Some((_, a))) if a + b > 0.0 => Some((b - a) / (b + a)),
                    _ => None,
                };
                for side in [1i8, -1] {
                    let signal = options
                        .local_signal
                        .and_then(|s| local.signal(s, side, e.rx, qty));
                    for &level in &options.levels {
                        if let Some((key, price)) = cell(
                            feed.book(),
                            side,
                            level,
                            &options.bins,
                            since,
                            reference,
                            signal,
                        ) {
                            for extra in std::iter::once(None)
                                .chain(options.extra_order_lots.iter().map(|l| Some(*l)))
                            {
                                pending.push(Pending {
                                    decided: e.t,
                                    mark0: mark_ticks,
                                    extra,
                                    side,
                                    price,
                                    key: key.clone(),
                                    mid0,
                                    imbalance,
                                });
                            }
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
        rested(
            &mut report,
            &l.key,
            l.extra,
            now - l.queue.t0.min(now),
            false,
            options.record_orders.then_some((l.queue.t0, l.rx0, l.imbalance)),
        );
    }
    report.replay = feed.stats();
    for p in &mut report.exit_probe {
        p.finish();
    }
    for close in &mut report.close_sweep {
        close.values.sort_by(f64::total_cmp);
        let v = &close.values;
        if !v.is_empty() {
            let q = |p: f64| v[((v.len() - 1) as f64 * p).round() as usize];
            close.quantiles = Some((q(0.5), q(0.95), q(0.99), v[v.len() - 1]));
        }
    }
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
    plan: &EstimatePlan,
) -> Result<(Estimate, Vec<Sample>)> {
    let mut feed = KrakenFeed::new(reader, &plan.sampling.symbol, plan.sampling.tick)?;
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
        plan_sha256: sha256_hex(&plan_bytes),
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
            match plan.sampling.reference_signal {
                Some(s) => format!("reference_bin bins the external reference signal {s:?} (receive-time aligned book-ticker mids of another instrument) at each decision; absent where the reference is unknown or stale. hidden is not conditioned."),
                None => "hidden is not conditioned (no filtered posterior per fill); reference_bin is absent without a reference source.".into(),
            },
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
        estimate_sha256: sha256_hex(estimate_bytes),
        control_sha256: sha256_hex(control_bytes),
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

/// A release's decisions on a replay (audit A8): the paired baseline runs
/// the release's own decision rule on its hypothetical orders. At each
/// decision the information state is the replay's: the catalog mode of the
/// run's orders and inventory (no order: empty; posted and not yet live:
/// placed and sent; live: resting with its filled lots; cancel decided:
/// cancel sent), the two `QuoteEdge` coordinates from the latest official
/// mark and the order price or touch, and a full risk budget. The decision
/// is the release's `decide` at its clock's decision time with the stated
/// error margin; an intervention moves the mode and the release decides
/// again (as the kernel does on an execution change), up to four times.
/// A state outside the release (an inventory or edge outside the value
/// domain) is unsupported: every order is withdrawn, as the service
/// withdraws resting quotes while its model is unavailable.
pub struct ReleaseDecider<'a> {
    pub release: &'a mm_core::contracts::ModelRelease,
    modes: Vec<mm_core::joint::parametric::CatalogMode>,
    /// Contract lots of one order.
    order_lots: i64,
    /// Least exchange ms between two decisions in the same execution state.
    pub interval_ms: u64,
}
/// What a release run decided.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReleaseStats {
    pub decisions: u64,
    pub unsupported: u64,
    /// Unsupported decisions by error message.
    pub unsupported_reasons: BTreeMap<String, u64>,
    /// Chosen actions (each round of a decision counts).
    pub chosen: BTreeMap<String, u64>,
    /// Bound on |Â − A| the run's gate used (None: unknown, no new risk).
    pub epsilon_a: Option<f64>,
    /// Decisions in the flat, empty mode; among them how often the best
    /// action without any margin was a post, and the quantiles (5, 50,
    /// 95 %) and maximum of the paired advantage of the best action over
    /// keeping (0 when keeping is best).
    pub flat_decisions: u64,
    pub flat_post_best: u64,
    pub flat_advantage_quantiles: Option<(f64, f64, f64)>,
    pub largest_flat_advantage: Option<f64>,
    /// In the flat mode, per side (bid, ask): Q(post) − Q(keep), the value
    /// of posting at the touch now against keeping, gate aside (money):
    /// quantiles (5, 50, 95 %) and maximum.
    pub flat_post_minus_keep_quantiles: [Option<(f64, f64, f64)>; 2],
    pub largest_flat_post_minus_keep: [Option<f64>; 2],
    #[serde(skip)]
    advantages: Vec<f64>,
    #[serde(skip)]
    post_minus_keep: [Vec<f64>; 2],
}
/// The replay's execution state of a run: inventory and, per side,
/// (price, cancel decided, live, filled lots).
type ReplayMode = (i64, [Option<(i64, bool, bool, i64)>; 2]);
impl<'a> ReleaseDecider<'a> {
    pub fn new(release: &'a mm_core::contracts::ModelRelease, interval_ms: u64) -> Result<Self> {
        let catalog = release
            .artifact
            .execution
            .as_ref()
            .and_then(|e| e.catalog.as_ref())
            .ok_or("release without an execution catalog")?;
        let contract = release
            .program
            .contract
            .as_ref()
            .ok_or("release without a contract")?;
        let json = |v: &dyn erased_json::Json| v.json();
        if release.artifact.clock.is_none()
            || json(&release.artifact.binding.features)
                != json(&crate::release_template::features())
            || catalog.order_lots.len() != 1
            || interval_ms == 0
        {
            return Err("not a two-sided quote-edge release".into());
        }
        Ok(Self {
            release,
            modes: catalog.modes(contract.units().lot)?,
            order_lots: catalog.order_lots[0],
            interval_ms,
        })
    }
    fn mode_of(
        &self,
        inventory: i64,
        sides: &[(i8, mm_core::joint::parametric::SideState)],
    ) -> Option<usize> {
        self.modes
            .iter()
            .position(|m| m.inventory_lots == inventory && m.sides == sides)
    }
    /// The margin of each release strategy.
    pub fn epsilon(&self, strategy: Strategy) -> Option<f64> {
        let error = &self.release.artifact.value.error;
        match strategy {
            Strategy::ReleaseNoMargin => Some(0.0),
            Strategy::ReleaseKnownTerms => Some(
                2.0 * error
                    .terms()
                    .iter()
                    .filter_map(|(_, t)| t.as_ref().map(|t| t.money))
                    .sum::<f64>(),
            ),
            _ => error.total(),
        }
    }
    /// Desired order price per side (bid, ask) after deciding, or why the
    /// state is unsupported.
    #[allow(clippy::too_many_arguments)]
    fn decide(
        &self,
        epsilon: Option<f64>,
        inventory: i64,
        mut sides: [(i8, mm_core::joint::parametric::SideState); 2],
        mut wants: [Option<i64>; 2],
        touch: [i64; 2],
        mark: f64,
        stats: &mut ReleaseStats,
    ) -> std::result::Result<[Option<i64>; 2], String> {
        use mm_core::joint::{
            parametric::{OrderPending, SideState},
            qvi::{Choice, Gate},
        };
        let artifact = &self.release.artifact;
        let (_, version) = artifact.identity().map_err(|e| e.to_string())?;
        let model = mm_core::joint::qvi_runtime::Versioned {
            model: &artifact.model,
            version: &version,
        };
        let time = artifact.clock.as_ref().map_or(0.0, |c| c.decision_time);
        let adds = |id: &str| -> mm_core::Result<bool> { Ok(id.starts_with("post")) };
        let gate = Gate {
            baseline: &artifact.baseline_action,
            value_bound: epsilon,
            restricted: None,
            gated: None,
            increases_risk: &adds,
        };
        for round in 0..4 {
            let mode = self
                .mode_of(inventory, &sides)
                .ok_or_else(|| "execution state outside the catalog".to_string())?;
            let price = |k: usize| wants[k].unwrap_or(touch[k]) as f64;
            let state = mm_core::joint::qvi::State {
                mode,
                coordinates: vec![mark - price(0), price(1) - mark, 1.0],
            };
            if round == 0 && inventory == 0 && sides.iter().all(|(_, s)| *s == SideState::Empty) {
                let open = Gate {
                    baseline: &artifact.baseline_action,
                    value_bound: Some(0.0),
                    restricted: None,
                    gated: None,
                    increases_risk: &|_: &str| Ok(false),
                };
                if let Ok(d) = artifact.value.decide(
                    &model,
                    time,
                    &state,
                    artifact.maximum_review_seconds,
                    &open,
                ) {
                    stats.flat_decisions += 1;
                    let a = d.advantage.unwrap_or(0.0).max(0.0);
                    if matches!(&d.choice, Choice::Intervene(id) if id.starts_with("post")) {
                        stats.flat_post_best += 1;
                    }
                    stats.advantages.push(a);
                    stats.largest_flat_advantage =
                        Some(stats.largest_flat_advantage.map_or(a, |x: f64| x.max(a)));
                    // Q(post) at the post's destination, against Q(keep).
                    for k in 0..2 {
                        let mut posted = sides;
                        posted[k].1 = SideState::Order {
                            total_lots: self.order_lots,
                            filled_lots: 0,
                            pending: OrderPending::Place(mm_core::engine::CommandStatus::Prepared),
                        };
                        let Some(destination) = self.mode_of(inventory, &posted) else {
                            continue;
                        };
                        let at = mm_core::joint::qvi::State {
                            mode: destination,
                            coordinates: state.coordinates.clone(),
                        };
                        if let Ok(q) =
                            artifact
                                .value
                                .value(time, &at, &artifact.value.model_version)
                        {
                            stats.post_minus_keep[k].push(q - d.continuation_value);
                        }
                    }
                }
            }
            let decision = artifact
                .value
                .decide(&model, time, &state, artifact.maximum_review_seconds, &gate)
                .map_err(|e| e.to_string())?;
            let id = match &decision.choice {
                Choice::Wait(_) => {
                    *stats
                        .chosen
                        .entry(artifact.baseline_action.clone())
                        .or_default() += 1;
                    break;
                }
                Choice::Intervene(id) => id.clone(),
                other => return Err(format!("{other:?}")),
            };
            *stats.chosen.entry(id.clone()).or_default() += 1;
            let k = usize::from(!id.ends_with("bid"));
            if id.starts_with("post") {
                sides[k].1 = SideState::Order {
                    total_lots: self.order_lots,
                    filled_lots: 0,
                    pending: OrderPending::Place(mm_core::engine::CommandStatus::Prepared),
                };
                wants[k] = Some(touch[k]);
            } else {
                let SideState::Order {
                    total_lots,
                    filled_lots,
                    ..
                } = sides[k].1
                else {
                    return Err("cancel without an order".into());
                };
                sides[k].1 = SideState::Order {
                    total_lots,
                    filled_lots,
                    pending: OrderPending::Cancel(mm_core::engine::CommandStatus::Prepared),
                };
                wants[k] = None;
            }
        }
        Ok(wants)
    }
}
impl ReleaseStats {
    fn finish(&mut self) {
        for k in 0..2 {
            let mut v = std::mem::take(&mut self.post_minus_keep[k]);
            if v.is_empty() {
                continue;
            }
            v.sort_by(f64::total_cmp);
            let q = |p: f64| v[((v.len() - 1) as f64 * p).round() as usize];
            self.flat_post_minus_keep_quantiles[k] = Some((q(0.05), q(0.5), q(0.95)));
            self.largest_flat_post_minus_keep[k] = v.last().copied();
        }
        if self.advantages.is_empty() {
            return;
        }
        let mut v = std::mem::take(&mut self.advantages);
        v.sort_by(f64::total_cmp);
        let q = |p: f64| v[((v.len() - 1) as f64 * p).round() as usize];
        self.flat_advantage_quantiles = Some((q(0.05), q(0.5), q(0.95)));
    }
}
mod erased_json {
    pub trait Json {
        fn json(&self) -> serde_json::Value;
    }
    impl<T: serde::Serialize> Json for T {
        fn json(&self) -> serde_json::Value {
            serde_json::to_value(self).unwrap_or(serde_json::Value::Null)
        }
    }
}
/// The desired (bid, ask) of a release run at exchange time `t`.
fn release_wants(
    decider: &ReleaseDecider<'_>,
    run: &mut Run,
    options: &PairedOptions,
    quoting: bool,
    touch: [i64; 2],
    mark: Option<f64>,
    t: u64,
) -> [(i8, Option<i64>); 2] {
    use mm_core::joint::parametric::{OrderPending, SideState};
    let none = [(1i8, None), (-1i8, None)];
    let current = [
        run.orders.bid.as_ref().map(|o| o.price),
        run.orders.ask.as_ref().map(|o| o.price),
    ];
    let keep = [(1i8, current[0]), (-1i8, current[1])];
    if !quoting {
        return none;
    }
    let qty = options.order_lots * options.lot;
    let state_of = |o: &Option<Resting>| -> (SideState, Option<(i64, bool, bool, i64)>) {
        let Some(o) = o else {
            return (SideState::Empty, None);
        };
        let filled = o
            .queue
            .as_ref()
            .map_or(0, |q| ((qty - q.remaining()) / options.lot).round() as i64);
        let pending = if o.cancel_at.is_some() {
            OrderPending::Cancel(mm_core::engine::CommandStatus::Attempted)
        } else if o.queue.is_none() {
            OrderPending::Place(mm_core::engine::CommandStatus::Attempted)
        } else {
            OrderPending::Resting
        };
        (
            SideState::Order {
                total_lots: decider.order_lots,
                filled_lots: filled,
                pending,
            },
            Some((o.price, o.cancel_at.is_some(), o.queue.is_some(), filled)),
        )
    };
    let (bid, bid_key) = state_of(&run.orders.bid);
    let (ask, ask_key) = state_of(&run.orders.ask);
    let inventory = run.inventory.round() as i64;
    let key: ReplayMode = (inventory, [bid_key, ask_key]);
    if t < run.next_decision && run.last_mode == Some(key) {
        return keep;
    }
    run.next_decision = t + decider.interval_ms;
    run.last_mode = Some(key);
    let epsilon = decider.epsilon(run.strategy);
    run.release.epsilon_a = epsilon;
    run.release.decisions += 1;
    let Some(mark) = mark else {
        run.release.unsupported += 1;
        *run.release
            .unsupported_reasons
            .entry("no official mark since the book became valid".into())
            .or_default() += 1;
        return none;
    };
    match decider.decide(
        epsilon,
        inventory,
        [(1, bid), (-1, ask)],
        current,
        touch,
        mark,
        &mut run.release,
    ) {
        Ok(wants) => [(1i8, wants[0]), (-1i8, wants[1])],
        Err(reason) => {
            run.release.unsupported += 1;
            *run.release.unsupported_reasons.entry(reason).or_default() += 1;
            none
        }
    }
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
    /// The fixed-spread rule filtered by an offline [`ScenarioTable`]:
    /// a side is quoted only while its scenario cell's conservative
    /// per-fill edge (against the order's price) exceeds the maker fee and
    /// the margin. Research only; the kernel has no such gate.
    ScenarioGated,
    /// The release's own decision rule ([`ReleaseDecider`]) with its gate
    /// as released (an unknown error term admits no new risk).
    Release,
    /// Hypothetical: the release's rule with the margin twice the sum of
    /// its known error terms only (unknown terms left out).
    ReleaseKnownTerms,
    /// Hypothetical: the release's rule with no error margin.
    ReleaseNoMargin,
}
impl Strategy {
    pub fn is_release(self) -> bool {
        matches!(
            self,
            Strategy::Release | Strategy::ReleaseKnownTerms | Strategy::ReleaseNoMargin
        )
    }
}

/// Offline admission by scenario cell (estimate `from_price` scenario
/// cells: worst lower bound over the horizons of the per-fill edge before
/// fees, bp). A cell without a bound is absent: never quoted.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScenarioTable {
    pub estimate_sha256: String,
    pub bins: Bins,
    /// The estimate's reference signal (what its `reference_bin` bins).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_signal: Option<ReferenceSignal>,
    pub cells: BTreeMap<CellKey, f64>,
}
impl ScenarioTable {
    /// From an estimate file's bytes.
    pub fn of(bytes: &[u8]) -> Result<Self> {
        let estimate: Estimate = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
        if estimate.format != ESTIMATE_FORMAT {
            return Err("not an adverse selection estimate".into());
        }
        let table = estimate
            .from_price
            .ok_or("the estimate has no from-price table")?;
        let cells = table
            .scenario_cells
            .iter()
            .filter_map(|c| Some((c.key.clone(), c.worst_lower_bp()?)))
            .collect();
        Ok(Self {
            estimate_sha256: sha256_hex(bytes),
            reference_signal: estimate.plan.sampling.reference_signal,
            bins: estimate.plan.sampling.bins,
            cells,
        })
    }
    fn admits(
        &self,
        book: &Book,
        side: i8,
        since_change_ms: Option<u64>,
        reference: Option<f64>,
        maker_fee_millibp: i64,
        margin_millibp: i64,
    ) -> bool {
        let Some((key, _)) = cell(book, side, 0, &self.bins, since_change_ms, reference, None)
        else {
            return false;
        };
        self.cells
            .get(&key)
            .is_some_and(|lower| *lower * 1_000.0 > (maker_fee_millibp + margin_millibp) as f64)
    }
}

fn default_taker_fee_millibp() -> i64 {
    4_000
}
fn default_block_lengths() -> Vec<usize> {
    vec![1, 5, 15, 30]
}
fn default_queue_models() -> Vec<QueueModel> {
    vec![QueueModel::Estimate]
}
fn default_horizons() -> Vec<f64> {
    vec![1.0, 5.0, 60.0]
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
    /// Taker fee of every forced close (end of the replay, fills assumed
    /// while the book was unknown). An input assumption, not an account
    /// rate; default 4 bp.
    #[serde(default = "default_taker_fee_millibp")]
    pub taker_fee_millibp: i64,
    pub gate_margin_millibp: i64,
    /// Accounting block for the paired differences and the bootstrap.
    pub block_ms: u64,
    pub bootstrap: usize,
    pub seed: u64,
    /// Markout horizon of the headline per-fill net value.
    pub markout_s: f64,
    /// Horizons of the per-fill net values reported besides it.
    #[serde(default = "default_horizons")]
    pub per_fill_horizons_s: Vec<f64>,
    /// Block lengths (in accounting blocks) of the circular block
    /// bootstrap; the headline interval is the widest of them.
    #[serde(default = "default_block_lengths")]
    pub bootstrap_block_lengths: Vec<usize>,
    /// Every strategy runs under each queue model.
    #[serde(default = "default_queue_models")]
    pub queue_models: Vec<QueueModel>,
    /// Binance only: the production decoder's integer units.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub units: Option<Units>,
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
    queue: QueueModel,
    orders: Book2,
    /// Lots.
    inventory: f64,
    /// Quote currency (price unit x base quantity), fees included.
    cash: f64,
    fees: f64,
    taker_fees: f64,
    fills: Vec<Fill>,
    /// Fills assumed while the book was unknown, not yet closed (lots).
    blind_lots: f64,
    blind_fills: u64,
    /// Cash of closing blind fills at the worst visible price, against
    /// marking them at the mid when they were assumed (quote currency).
    blind_cost: f64,
    posts: u64,
    refused_marketable: u64,
    gate_refusals: u64,
    /// Marked wealth at the end of each block.
    marks: Vec<f64>,
    /// Exchange ms spent at each inventory, in orders.
    inventory_ms: BTreeMap<i64, u64>,
    release: ReleaseStats,
    next_decision: u64,
    last_mode: Option<ReplayMode>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PerFill {
    pub horizon_s: f64,
    /// Mean per-fill value at the horizon against the fill price net of the
    /// maker fee, bp, with its time-block standard error.
    pub net_bp: Option<f64>,
    pub net_se_bp: Option<f64>,
    pub marked: usize,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StrategyReport {
    pub strategy: Strategy,
    pub queue: QueueModel,
    pub posts: u64,
    pub refused_marketable: u64,
    /// Events at which the gate withheld a side (an evaluation count, not
    /// a count of distinct quotes).
    pub gate_refusals: u64,
    pub fills: usize,
    pub buys: usize,
    pub sells: usize,
    /// Fills assumed because the book became unknown with the order
    /// resting (or in flight), and what closing them cost.
    pub blind_fills: u64,
    pub blind_close_cost: f64,
    pub final_inventory_lots: f64,
    /// Marked to the last mid, fees paid; quote currency.
    pub marked_wealth: f64,
    pub fees: f64,
    pub taker_fees: f64,
    /// Marked wealth less closing the final inventory by sweeping the last
    /// valid book plus the taker fee.
    pub wealth_after_exit: f64,
    pub wealth_after_exit_per_hour: f64,
    pub fills_per_hour: f64,
    /// Headline: per-fill value at `markout_s` net of the maker fee, bp.
    pub per_fill_net_bp: Option<f64>,
    pub per_fill_net_se_bp: Option<f64>,
    pub per_fill_marked: usize,
    pub per_fill: Vec<PerFill>,
    /// Share of the window's exchange time at each inventory (in orders).
    pub inventory_time_share: BTreeMap<i64, f64>,
    /// Release strategies only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<ReleaseStats>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BootstrapInterval {
    pub block_length: usize,
    pub interval_95: Option<(f64, f64)>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairedDifference {
    pub strategy: Strategy,
    pub baseline: Strategy,
    pub queue: QueueModel,
    pub blocks: usize,
    /// Mean per-block wealth difference (strategy - baseline), quote
    /// currency per block, with the widest 2.5 % / 97.5 % circular block
    /// bootstrap bounds over `by_block_length`.
    pub mean_per_block: f64,
    pub per_hour: f64,
    pub bootstrap_95: Option<(f64, f64)>,
    pub by_block_length: Vec<BootstrapInterval>,
    /// Sum over the replayed window (not extrapolated to any other span).
    pub total: f64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairedReport {
    pub window_ms: (u64, u64),
    pub hours: f64,
    pub blocks: usize,
    pub block_ms: u64,
    pub maker_fee_millibp: i64,
    /// Input assumption, not an account rate.
    pub taker_fee_millibp_assumed: i64,
    pub strategies: Vec<StrategyReport>,
    pub paired: Vec<PairedDifference>,
    pub replay: BTreeMap<String, u64>,
    pub caveats: Vec<String>,
}

impl Run {
    fn new(strategy: Strategy, queue: QueueModel) -> Self {
        Self {
            strategy,
            queue,
            orders: Book2::default(),
            inventory: 0.0,
            cash: 0.0,
            fees: 0.0,
            taker_fees: 0.0,
            fills: vec![],
            blind_lots: 0.0,
            blind_fills: 0,
            blind_cost: 0.0,
            posts: 0,
            refused_marketable: 0,
            gate_refusals: 0,
            marks: vec![],
            inventory_ms: BTreeMap::new(),
            release: ReleaseStats::default(),
            next_decision: 0,
            last_mode: None,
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
/// replacement one value at a time (block length 1).
pub fn bootstrap_mean_95(values: &[f64], resamples: usize, seed: u64) -> Option<(f64, f64)> {
    circular_block_bootstrap_95(values, 1, resamples, seed)
}
/// 2.5 % and 97.5 % quantiles of the mean of the series `values` under
/// the circular block bootstrap (Politis and Romano): each resample
/// concatenates blocks of `block_length` consecutive values starting at
/// uniformly drawn positions, wrapping around, cut to the series length.
/// Longer blocks keep more of the serial dependence (inventory carried
/// across accounting blocks); `None` when the series is shorter than two
/// blocks.
pub fn circular_block_bootstrap_95(
    values: &[f64],
    block_length: usize,
    resamples: usize,
    seed: u64,
) -> Option<(f64, f64)> {
    let n = values.len();
    if block_length == 0 || n < 2 * block_length || resamples < 40 {
        return None;
    }
    let mut rng = SplitMix(seed ^ (block_length as u64).wrapping_mul(0x5851_F42D));
    let mut means: Vec<f64> = (0..resamples)
        .map(|_| {
            let mut sum = 0.0;
            let mut taken = 0;
            while taken < n {
                let start = rng.below(n);
                for k in 0..block_length.min(n - taken) {
                    sum += values[(start + k) % n];
                }
                taken += block_length.min(n - taken);
            }
            sum / n as f64
        })
        .collect();
    means.sort_by(f64::total_cmp);
    let q = |p: f64| means[((resamples - 1) as f64 * p).round() as usize];
    Some((q(0.025), q(0.975)))
}

/// Average price of taking `quantity` (base units) from `book` on the
/// side opposite to `side` (a sell of a long: bids, descending), and
/// whether the visible depth covered it (the rest is priced at the last
/// level reached, one tick worse per further lot is not assumed).
/// Average price of closing an inventory of sign `side` and size
/// `quantity` by sweeping `book`, and whether the depth covered it. The
/// uncovered rest is priced at the `support` edge (`[minimum, maximum]`
/// ticks); without a support an uncovered sweep has no price.
pub(crate) fn close_sweep(
    book: &Book,
    side: i8,
    quantity: f64,
    support: Option<[f64; 2]>,
) -> (Option<f64>, bool) {
    let levels: Box<dyn Iterator<Item = (&i64, &f64)>> = if side > 0 {
        Box::new(book.bids.iter().rev())
    } else {
        Box::new(book.asks.iter())
    };
    let mut left = quantity;
    let mut cost = 0.0;
    for (p, q) in levels {
        let take = left.min(*q);
        cost += take * *p as f64;
        left -= take;
        if left <= EPS {
            return (Some(cost / quantity), true);
        }
    }
    let price = support.map(|[low, high]| {
        let edge = if side > 0 { low } else { high };
        (cost + left * edge) / quantity
    });
    (price, false)
}
fn sweep(book: &Book, side: i8, quantity: f64) -> Option<(f64, bool)> {
    let levels: Box<dyn Iterator<Item = (&i64, &f64)>> = if side > 0 {
        Box::new(book.bids.iter().rev())
    } else {
        Box::new(book.asks.iter())
    };
    let mut left = quantity;
    let mut cost = 0.0;
    let mut last = None;
    for (p, q) in levels {
        let take = left.min(*q);
        cost += take * *p as f64;
        left -= take;
        last = Some(*p);
        if left <= EPS {
            return Some((cost / quantity, true));
        }
    }
    // Uncovered remainder at the worst level seen (an underestimate of the
    // cost; flagged).
    let p = last? as f64;
    Some(((cost + left * p) / quantity, false))
}

/// Replays a Kraken Futures recording `reader` once and runs every
/// strategy on the same events, with one cost basis. `gate` is required
/// for [`Strategy::Gated`], `scenario` for [`Strategy::ScenarioGated`].
pub fn paired(
    reader: impl std::io::BufRead,
    options: &PairedOptions,
    strategies: &[Strategy],
    gate: Option<&mm_core::joint::adverse_selection::GateTable>,
) -> Result<PairedReport> {
    let mut feed = KrakenFeed::new(reader, &options.symbol, options.tick)?;
    paired_feed(&mut feed, options, strategies, gate, None)
}

/// [`paired`] on any [`Feed`]. Unfavourable assumptions, all stated in the
/// report:
/// - Orders are hypothetical (no impact) under each of the queue models.
/// - When the book becomes unknown (disconnect, sequence gap, missed
///   trades) every resting or in-flight order is assumed filled at its
///   price; once a book is visible again that position is closed by
///   taking liquidity at the worse of the last touch before and the sweep
///   price after, paying the taker fee.
/// - At the end the inventory is closed by sweeping the last valid book
///   (never at an assumed zero spread), paying the taker fee.
pub fn paired_feed(
    feed: &mut (impl Feed + ?Sized),
    options: &PairedOptions,
    strategies: &[Strategy],
    gate: Option<&mm_core::joint::adverse_selection::GateTable>,
    scenario: Option<&ScenarioTable>,
) -> Result<PairedReport> {
    paired_feed_with(feed, options, strategies, gate, scenario, None)
}
/// [`paired_feed`] with a release for the release strategies.
pub fn paired_feed_with(
    feed: &mut (impl Feed + ?Sized),
    options: &PairedOptions,
    strategies: &[Strategy],
    gate: Option<&mm_core::joint::adverse_selection::GateTable>,
    scenario: Option<&ScenarioTable>,
    release: Option<&ReleaseDecider<'_>>,
) -> Result<PairedReport> {
    if strategies.iter().any(|s| s.is_release()) && release.is_none() {
        return Err("the release strategies need a release".into());
    }
    if let Some(r) = release
        && (r.order_lots as f64 - options.order_lots).abs() > 1e-9
    {
        return Err("the release's order lots differ from the replay's".into());
    }
    if options.block_ms == 0
        || options.order_lots <= 0.0
        || options.lot <= 0.0
        || options.maximum_inventory_lots < options.order_lots
        || options.markout_s.is_nan()
        || options.markout_s <= 0.0
        || options
            .per_fill_horizons_s
            .iter()
            .any(|h| h.is_nan() || *h <= 0.0)
        || options.taker_fee_millibp < 0
        || options.bootstrap_block_lengths.is_empty()
        || options.bootstrap_block_lengths.contains(&0)
        || options.queue_models.is_empty()
        || strategies.is_empty()
    {
        return Err("invalid paired baseline options".into());
    }
    if strategies.contains(&Strategy::Gated) && gate.is_none() {
        return Err("the gated strategy needs an adverse selection table".into());
    }
    if strategies.contains(&Strategy::ScenarioGated) && scenario.is_none() {
        return Err("the scenario-gated strategy needs an estimate".into());
    }
    let mut track = ReferenceTrack::default();
    let mut mids = Mids::new(u64::MAX / 4);
    let mut runs: Vec<Run> = options
        .queue_models
        .iter()
        .flat_map(|q| strategies.iter().map(move |s| Run::new(*s, *q)))
        .collect();
    let qty = options.order_lots * options.lot;
    let taker = options.taker_fee_millibp as f64 / 1e7;
    let maker = options.maker_fee_millibp as f64 / 1e7;
    let mut first: Option<u64> = None;
    let mut last_t = 0;
    let mut last_mid: Option<f64> = None;
    let mut block_end: Option<u64> = None;
    let mut blocks = 0usize;
    // The last valid book, and whether the book is unknown since then.
    let mut last_valid: Option<Book> = None;
    let mut blind = false;
    let mut last_change: Option<u64> = None;
    let mut inventory_clock: Option<u64> = None;
    let in_window =
        |t: u64| options.from_ms.is_none_or(|f| t >= f) && options.until_ms.is_none_or(|u| t < u);
    let mark = |run: &Run, mid: f64| run.cash + run.inventory * options.lot * mid * options.tick;
    let mut mark_ticks: Option<f64> = None;
    while let Some(events) = feed.next_events()? {
        for e in events {
            if let Event::Mark(m) = e.event {
                mark_ticks = Some(m);
                continue;
            }
            if let Event::Reference { mid, local_mid } = e.event {
                track.push(e.rx, mid, local_mid.map(|m| m * options.tick));
                continue;
            }
            let t = e.t;
            last_t = t;
            if first.is_none() && feed.valid() && in_window(t) {
                first = Some(t);
                block_end = Some(t + options.block_ms);
                inventory_clock = Some(t);
            }
            // Time at each inventory (in orders) while in the window.
            if let Some(c) = inventory_clock
                && t > c
            {
                for run in &mut runs {
                    let k = (run.inventory / options.order_lots).round() as i64;
                    *run.inventory_ms.entry(k).or_default() += t - c;
                }
                inventory_clock = in_window(t).then_some(t);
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
                // Unknown book: every resting or in-flight order is assumed
                // filled at its price (unfavourable: the fills a blind
                // order gets are the adverse ones), to be closed at the
                // worst visible price once the book is known again.
                for run in &mut runs {
                    for side in [1i8, -1] {
                        let Some(order) = run.slot(side).take() else {
                            continue;
                        };
                        let remaining = order.queue.as_ref().map_or(qty, Queue::remaining);
                        if remaining <= EPS {
                            continue;
                        }
                        let notional = remaining * order.price as f64 * options.tick;
                        let fee = notional * maker;
                        run.cash -= f64::from(side) * notional + fee;
                        run.fees += fee;
                        let lots = f64::from(side) * remaining / options.lot;
                        run.inventory += lots;
                        run.blind_lots += lots;
                        run.blind_fills += 1;
                        if let Some(mid) = last_mid {
                            // Marked at the mid now; the close settles the rest.
                            run.blind_cost -=
                                lots * options.lot * (mid - order.price as f64) * options.tick;
                        }
                    }
                }
                if !blind {
                    last_valid = last_valid.or_else(|| Some(feed.book().clone()));
                }
                blind = true;
                mark_ticks = None;
                last_change = None;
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
                            let fee = notional * maker;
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
            let valid = feed.valid();
            let mid = if valid { feed.book().mid() } else { None };
            if mid.is_some() && last_mid.is_some() && mid != last_mid && !blind {
                last_change = Some(t);
            }
            mids.push(t, mid);
            if mid.is_some() {
                last_mid = mid;
            }
            if !valid || mid.is_none() {
                continue;
            }
            // The book is known again: close what was assumed filled while
            // it was not, at the worse of the touch before and the sweep now.
            if blind {
                let before = last_valid.take();
                for run in &mut runs {
                    // Only the part of the blind fills that adds to the
                    // position is exposure to close; a blind fill that
                    // reduced the position leaves nothing to close.
                    let close = if run.blind_lots * run.inventory > 0.0 {
                        run.blind_lots.signum() * run.blind_lots.abs().min(run.inventory.abs())
                    } else {
                        0.0
                    };
                    run.blind_lots = close;
                    if run.blind_lots.abs() <= EPS {
                        run.blind_lots = 0.0;
                        continue;
                    }
                    let side = if run.blind_lots > 0.0 { 1i8 } else { -1 };
                    let quantity = run.blind_lots.abs() * options.lot;
                    let now = sweep(feed.book(), side, quantity).map(|x| x.0);
                    let then = before.as_ref().and_then(|b| {
                        if side > 0 {
                            b.best_bid().map(|x| x.0 as f64)
                        } else {
                            b.best_ask().map(|x| x.0 as f64)
                        }
                    });
                    let price = match (now, then) {
                        (Some(a), Some(b)) if side > 0 => a.min(b),
                        (Some(a), Some(b)) => a.max(b),
                        (Some(a), None) | (None, Some(a)) => a,
                        (None, None) => continue,
                    };
                    let notional = quantity * price * options.tick;
                    let fee = notional * taker;
                    run.cash += f64::from(side) * notional - fee;
                    run.taker_fees += fee;
                    if let Some(m) = mid {
                        run.blind_cost +=
                            run.blind_lots * options.lot * (m - price) * options.tick + fee;
                    }
                    run.inventory -= run.blind_lots;
                    run.blind_lots = 0.0;
                }
                blind = false;
            }
            let book = feed.book();
            let (Some((bid, bq)), Some((ask, aq))) = (book.best_bid(), book.best_ask()) else {
                continue;
            };
            let since = last_change.map(|c| t - c.min(t));
            let quoting = in_window(t);
            let local = mid.map(|m| m * options.tick);
            for run in &mut runs {
                // Activate posts in flight.
                for side in [1i8, -1] {
                    let model = run.queue;
                    let slot = run.slot(side);
                    if let Some(order) = slot
                        && order.queue.is_none()
                        && t >= order.decided + options.latency_ms
                    {
                        if (side > 0 && order.price >= ask) || (side < 0 && order.price <= bid) {
                            *slot = None;
                            run.refused_marketable += 1;
                        } else {
                            order.queue = Some(Queue::with_model(
                                model,
                                side,
                                order.price,
                                qty,
                                t,
                                book.quantity(side, order.price),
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
                let release_run = run.strategy.is_release();
                let mut desired = |side: i8| -> Option<i64> {
                    if !quoting || !room(side) {
                        return None;
                    }
                    let touch = if side > 0 { bid } else { ask };
                    match run.strategy {
                        Strategy::NoTrade
                        | Strategy::Release
                        | Strategy::ReleaseKnownTerms
                        | Strategy::ReleaseNoMargin => None,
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
                        Strategy::ScenarioGated => {
                            if scenario.is_some_and(|s| {
                                s.admits(
                                    book,
                                    side,
                                    since,
                                    s.reference_signal
                                        .and_then(|sig| track.signal(sig, e.rx, local)),
                                    options.maker_fee_millibp,
                                    options.gate_margin_millibp,
                                )
                            }) {
                                Some(touch)
                            } else {
                                run.gate_refusals += 1;
                                None
                            }
                        }
                    }
                };
                let wants = if release_run {
                    let decider = release.ok_or("release strategy without a release")?;
                    release_wants(decider, run, options, quoting, [bid, ask], mark_ticks, t)
                } else {
                    [(1i8, desired(1)), (-1i8, desired(-1))]
                };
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
            last_valid = None;
        }
    }
    let first = first.ok_or("no valid book in the replay window")?;
    let final_mid = last_mid.ok_or("no mid in the replay")?;
    let end_t = options.until_ms.map_or(last_t, |u| u.min(last_t));
    if let Some(c) = inventory_clock
        && end_t > c
    {
        for run in &mut runs {
            let k = (run.inventory / options.order_lots).round() as i64;
            *run.inventory_ms.entry(k).or_default() += end_t - c;
        }
    }
    // Close the whole inventory on the last book that was valid (a blind
    // remainder at the worse of its touch and that sweep, as above).
    let final_book = if feed.valid() {
        Some(feed.book().clone())
    } else {
        last_valid.clone()
    };
    let exit_value = |run: &Run| -> Result<(f64, f64)> {
        if run.inventory.abs() <= EPS {
            return Ok((0.0, 0.0));
        }
        let book = final_book
            .as_ref()
            .ok_or("no valid book to close the final inventory on")?;
        let side = if run.inventory > 0.0 { 1i8 } else { -1 };
        let quantity = run.inventory.abs() * options.lot;
        let (price, _) = sweep(book, side, quantity).ok_or("empty book at the end")?;
        let notional = quantity * price * options.tick;
        let fee = notional * taker;
        // Cash received (sell) or paid (buy) at the sweep, against marking
        // the inventory at the final mid.
        let cost = f64::from(side) * quantity * (final_mid - price) * options.tick + fee;
        Ok((cost, fee))
    };
    // The last, partial block closes at the end of the replay, after the
    // forced close.
    let exits: Vec<(f64, f64)> = runs.iter().map(exit_value).collect::<Result<_>>()?;
    if block_end.is_some() || blocks == 0 {
        for (run, (cost, _)) in runs.iter_mut().zip(&exits) {
            let w = mark(run, final_mid) - cost;
            run.marks.push(w);
        }
        blocks += 1;
    } else {
        for (run, (cost, _)) in runs.iter_mut().zip(&exits) {
            if let Some(last) = run.marks.last_mut() {
                *last -= cost;
            }
        }
    }
    let hours = (end_t.saturating_sub(first)) as f64 / 3.6e6;
    let per_hour = |x: f64| if hours > 0.0 { x / hours } else { f64::NAN };
    let per_fill = |run: &Run, horizon_s: f64| -> PerFill {
        let ms = (horizon_s * 1_000.0).round() as u64;
        let mut values = Vec::new();
        let mut blocks_of = Vec::new();
        for f in &run.fills {
            if let Some(mid) = mids.at(f.t + ms)
                && f.t + ms <= last_t
            {
                let v = f64::from(f.side) * (mid - f.price as f64) / f.price as f64 * 1e4
                    - options.maker_fee_millibp as f64 / 1_000.0;
                values.push(v);
                blocks_of.push(f.t / options.block_ms);
            }
        }
        if values.is_empty() {
            return PerFill {
                horizon_s,
                net_bp: None,
                net_se_bp: None,
                marked: 0,
            };
        }
        let m = values.iter().sum::<f64>() / values.len() as f64;
        let se = mm_core::joint::adverse_selection::block_standard_error(&values, &blocks_of);
        PerFill {
            horizon_s,
            net_bp: Some(m),
            net_se_bp: se,
            marked: values.len(),
        }
    };
    let strategies_report: Vec<StrategyReport> = runs
        .iter()
        .zip(&exits)
        .map(|(run, (cost, fee))| {
            let marked = mark(run, final_mid);
            let headline = per_fill(run, options.markout_s);
            let total_ms: u64 = run.inventory_ms.values().sum();
            StrategyReport {
                strategy: run.strategy,
                queue: run.queue,
                posts: run.posts,
                refused_marketable: run.refused_marketable,
                gate_refusals: run.gate_refusals,
                fills: run.fills.len(),
                buys: run.fills.iter().filter(|f| f.side > 0).count(),
                sells: run.fills.iter().filter(|f| f.side < 0).count(),
                blind_fills: run.blind_fills,
                blind_close_cost: run.blind_cost,
                final_inventory_lots: run.inventory,
                marked_wealth: marked,
                fees: run.fees,
                taker_fees: run.taker_fees + fee,
                wealth_after_exit: marked - cost,
                wealth_after_exit_per_hour: per_hour(marked - cost),
                fills_per_hour: per_hour(run.fills.len() as f64),
                per_fill_net_bp: headline.net_bp,
                per_fill_net_se_bp: headline.net_se_bp,
                per_fill_marked: headline.marked,
                per_fill: options
                    .per_fill_horizons_s
                    .iter()
                    .map(|h| per_fill(run, *h))
                    .collect(),
                inventory_time_share: run
                    .inventory_ms
                    .iter()
                    .map(|(k, ms)| (*k, *ms as f64 / total_ms.max(1) as f64))
                    .collect(),
                release: run.strategy.is_release().then(|| {
                    let mut stats = run.release.clone();
                    stats.finish();
                    stats
                }),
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
            if a.queue != b.queue {
                continue;
            }
            let (da, db) = (increments(a), increments(b));
            let d: Vec<f64> = da.iter().zip(&db).map(|(x, y)| x - y).collect();
            if d.is_empty() {
                continue;
            }
            let by_block_length: Vec<BootstrapInterval> = options
                .bootstrap_block_lengths
                .iter()
                .map(|l| BootstrapInterval {
                    block_length: *l,
                    interval_95: circular_block_bootstrap_95(
                        &d,
                        *l,
                        options.bootstrap,
                        options.seed,
                    ),
                })
                .collect();
            let widest = by_block_length
                .iter()
                .filter_map(|b| b.interval_95)
                .reduce(|x, y| (x.0.min(y.0), x.1.max(y.1)));
            let total: f64 = d.iter().sum();
            paired.push(PairedDifference {
                strategy: a.strategy,
                baseline: b.strategy,
                queue: a.queue,
                blocks: d.len(),
                mean_per_block: total / d.len() as f64,
                per_hour: per_hour(total),
                bootstrap_95: widest,
                by_block_length,
                total,
            });
        }
    }
    Ok(PairedReport {
        window_ms: (first, end_t),
        hours,
        blocks,
        block_ms: options.block_ms,
        maker_fee_millibp: options.maker_fee_millibp,
        taker_fee_millibp_assumed: options.taker_fee_millibp,
        strategies: strategies_report,
        paired,
        replay: feed.stats(),
        caveats: vec![
            "Hypothetical orders: not in the replayed queue, no market impact; our own queue position, toxicity and impact are unknown (audit D2). Front is the favourable and Back the unfavourable bound of the per-fill value; neither bounds the total, which also scales with the number of fills.".into(),
            "A post is live only after latency_ms and a cancel takes latency_ms.".into(),
            "While the book is unknown every resting or in-flight order is assumed filled at its price and closed, once a book is visible, at the worse of the touch before and the sweep after, paying the taker fee.".into(),
            "The final inventory is closed by sweeping the last valid book and paying the taker fee; the taker fee is an input assumption (taker_fee_millibp_assumed), not an account rate.".into(),
            "Totals and per-hour figures cover the replayed window only; no per-day or annual figure is implied.".into(),
            "Replay or synthetic results are not production evidence; not verified against a live venue.".into(),
            "Gated is the fixed-spread rule filtered by the kernel admission gate, not the released model's decision; ScenarioGated filters by an offline scenario table the kernel does not have.".into(),
        ],
    })
}

// ---------------------------------------------------------------------------
// External reference price: another instrument's book ticker (the same
// coin's USDT perpetual for a USDC one), aligned by the recorder's receive
// clock.

/// A reference signal observable before a quote is placed, in bp.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReferenceSignal {
    /// Change of the reference mid over the last `window_ms` of receive
    /// time: `(mid(now) / mid(now − window) − 1) × 10⁴`.
    Change { window_ms: u64 },
    /// Deviation of the reference mid from the replayed instrument's touch
    /// mid, `ln(reference / local) × 10⁴`, less its exponential moving
    /// average over `REFERENCE_BASIS_MS` (the two quote currencies' basis).
    Deviation,
}
/// Time constant of the basis removed from [`ReferenceSignal::Deviation`].
pub const REFERENCE_BASIS_MS: f64 = 60_000.0;
/// A reference mid older than this is unknown.
pub const REFERENCE_STALE_MS: u64 = 5_000;
/// Receive-time history kept for [`ReferenceSignal::Change`].
const REFERENCE_KEEP_MS: u64 = 10_000;

/// Reference mids by receive time (ms of the recorder's monotonic clock).
#[derive(Debug, Clone, Default)]
pub struct ReferenceTrack {
    quotes: VecDeque<(u64, f64)>,
    /// (receive ms, EMA of ln(reference / local) in bp).
    basis: Option<(u64, f64)>,
    pub quotes_seen: u64,
}
impl ReferenceTrack {
    pub fn push(&mut self, rx_ms: u64, mid: f64, local_mid: Option<f64>) {
        if !(mid.is_finite() && mid > 0.0) {
            return;
        }
        self.quotes_seen += 1;
        self.quotes.push_back((rx_ms, mid));
        while self
            .quotes
            .front()
            .is_some_and(|q| rx_ms.saturating_sub(q.0) > REFERENCE_KEEP_MS)
            && self.quotes.len() > 1
        {
            self.quotes.pop_front();
        }
        if let Some(local) = local_mid.filter(|l| l.is_finite() && *l > 0.0) {
            let raw = (mid / local).ln() * 1e4;
            self.basis = Some(match self.basis {
                None => (rx_ms, raw),
                Some((at, b)) => {
                    let dt = rx_ms.saturating_sub(at) as f64;
                    let w = 1.0 - (-dt / REFERENCE_BASIS_MS).exp();
                    (rx_ms, b + w * (raw - b))
                }
            });
        }
    }
    /// The reference mid in force at `rx_ms` (last quote at or before it),
    /// unless it is older than [`REFERENCE_STALE_MS`].
    pub fn mid_at(&self, rx_ms: u64) -> Option<f64> {
        let i = self.quotes.partition_point(|q| q.0 <= rx_ms);
        let (at, mid) = *self.quotes.get(i.checked_sub(1)?)?;
        (rx_ms.saturating_sub(at) <= REFERENCE_STALE_MS).then_some(mid)
    }
    pub fn signal(
        &self,
        signal: ReferenceSignal,
        rx_ms: u64,
        local_mid: Option<f64>,
    ) -> Option<f64> {
        let now = self.mid_at(rx_ms)?;
        match signal {
            ReferenceSignal::Change { window_ms } => {
                let then_at = rx_ms.checked_sub(window_ms)?;
                // The history must reach back to the window's start.
                if self.quotes.front().is_none_or(|q| q.0 > then_at) {
                    return None;
                }
                let i = self.quotes.partition_point(|q| q.0 <= then_at);
                let then = self.quotes.get(i.checked_sub(1)?)?.1;
                Some((now / then - 1.0) * 1e4)
            }
            ReferenceSignal::Deviation => {
                let local = local_mid.filter(|l| l.is_finite() && *l > 0.0)?;
                let (_, basis) = self.basis?;
                Some((now / local).ln() * 1e4 - basis)
            }
        }
    }
}

/// A local pre-quote condition of the replayed instrument, from events
/// received at or before the decision (receive clock, ms).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalSignal {
    /// The order side's touch quantity now against `window_ms` ago,
    /// `q_now / q_then − 1`; NaN (a bin of its own) when that touch price
    /// changed in the window.
    TouchQuantityChange { window_ms: u64 },
    /// Taker volume of the last `window_ms` into the order's side (taker
    /// sells for a bid, buys for an ask) less the volume the other way,
    /// in order sizes: positive = flow hitting the order's side.
    TakerFlow { window_ms: u64 },
}
/// History kept for [`LocalSignal`].
const LOCAL_KEEP_MS: u64 = 5_000;
/// Receive-time touch states and taker trades of the replayed instrument.
#[derive(Debug, Clone, Default)]
pub struct LocalTrack {
    /// Per side (0 bid, 1 ask): (receive ms, touch price, touch quantity),
    /// one entry per change.
    touch: [VecDeque<(u64, i64, f64)>; 2],
    /// (receive ms, taker side × quantity).
    trades: VecDeque<(u64, f64)>,
}
impl LocalTrack {
    pub fn trade(&mut self, rx: u64, taker: i8, qty: f64) {
        self.trades.push_back((rx, f64::from(taker) * qty));
        while self
            .trades
            .front()
            .is_some_and(|t| rx.saturating_sub(t.0) > LOCAL_KEEP_MS)
        {
            self.trades.pop_front();
        }
    }
    pub fn touch(&mut self, rx: u64, book: &Book) {
        for (i, best) in [book.best_bid(), book.best_ask()].into_iter().enumerate() {
            let h = &mut self.touch[i];
            let Some((p, q)) = best else {
                h.clear();
                continue;
            };
            if h.back().is_none_or(|b| b.1 != p || b.2 != q) {
                h.push_back((rx, p, q));
            }
            // Keep one state at or before the oldest window start.
            while h.len() > 1 && rx.saturating_sub(h[1].0) > LOCAL_KEEP_MS {
                h.pop_front();
            }
        }
    }
    pub fn clear_touch(&mut self) {
        self.touch = Default::default();
    }
    pub fn signal(&self, s: LocalSignal, side: i8, rx: u64, order_qty: f64) -> Option<f64> {
        match s {
            LocalSignal::TouchQuantityChange { window_ms } => {
                let h = &self.touch[usize::from(side < 0)];
                let (_, p_now, q_now) = *h.back()?;
                let then_at = rx.checked_sub(window_ms)?;
                // The history must reach back to the window's start.
                let i = h.partition_point(|x| x.0 <= then_at);
                let (_, p_then, q_then) = *h.get(i.checked_sub(1)?)?;
                if p_then != p_now {
                    return Some(f64::NAN);
                }
                (q_then > 0.0).then(|| q_now / q_then - 1.0)
            }
            LocalSignal::TakerFlow { window_ms } => {
                let from = rx.saturating_sub(window_ms);
                let net: f64 = self
                    .trades
                    .iter()
                    .filter(|t| t.0 > from && t.0 <= rx)
                    .map(|t| t.1)
                    .sum();
                (order_qty > 0.0).then(|| -f64::from(side) * net / order_qty)
            }
        }
    }
}

/// Smallest recent `receive − exchange` time of the replayed instrument's
/// trades (ms, over the last 60 s of receive time): maps a receive time to
/// the exchange time it was received at, up to the inbound latency.
#[derive(Debug, Clone, Default)]
pub struct ReceiveOffset {
    window: VecDeque<(u64, i64)>,
}
impl ReceiveOffset {
    const WINDOW_MS: u64 = 60_000;
    pub fn observe(&mut self, rx_ms: u64, t_ms: u64) {
        let offset = rx_ms as i64 - t_ms as i64;
        while self.window.back().is_some_and(|w| w.1 >= offset) {
            self.window.pop_back();
        }
        self.window.push_back((rx_ms, offset));
        while self
            .window
            .front()
            .is_some_and(|w| rx_ms.saturating_sub(w.0) > Self::WINDOW_MS)
            && self.window.len() > 1
        {
            self.window.pop_front();
        }
    }
    pub fn exchange_time(&self, rx_ms: u64) -> Option<u64> {
        let offset = self.window.front()?.1;
        u64::try_from(rx_ms as i64 - offset).ok()
    }
}

/// Book-ticker mids of one symbol in a Binance `/public` recording file
/// (`bn-*`, `{"c":..,"w":..,"m":..,"r":{"stream":"<sym>@bookTicker",..}}`),
/// with the recorder's monotonic receive time `m`. Other lines are skipped.
pub struct ReferenceLines<R> {
    reader: R,
    stream: String,
    buffer: String,
    pub lines: u64,
    pub quotes: u64,
}
impl<R: std::io::BufRead> ReferenceLines<R> {
    pub fn new(reader: R, symbol: &str) -> Self {
        Self {
            reader,
            stream: format!("\"stream\":\"{}@bookTicker\"", symbol.to_ascii_lowercase()),
            buffer: String::new(),
            lines: 0,
            quotes: 0,
        }
    }
    /// Next (receive ns, mid in price units).
    pub fn next_quote(&mut self) -> Result<Option<(u64, f64)>> {
        fn after<'a>(line: &'a str, key: &str) -> Option<&'a str> {
            let at = line.find(key)? + key.len();
            Some(&line[at..])
        }
        fn number(rest: &str) -> Option<&str> {
            let end = rest
                .find(|c: char| !(c.is_ascii_digit() || c == '.'))
                .unwrap_or(rest.len());
            (end > 0).then(|| &rest[..end])
        }
        loop {
            self.buffer.clear();
            if self
                .reader
                .read_line(&mut self.buffer)
                .map_err(|e| e.to_string())?
                == 0
            {
                return Ok(None);
            }
            self.lines += 1;
            let line = self.buffer.as_str();
            if !line.contains(self.stream.as_str()) {
                continue;
            }
            // The message (stream name and data, in either key order).
            let Some(data) = after(line, "\"r\":") else {
                continue;
            };
            let m = after(line, "\"m\":").and_then(number);
            let b = after(data, "\"b\":\"").and_then(number);
            let a = after(data, "\"a\":\"").and_then(number);
            if let (Some(m), Some(b), Some(a)) = (m, b, a)
                && let (Ok(m), Ok(b), Ok(a)) =
                    (m.parse::<u64>(), b.parse::<f64>(), a.parse::<f64>())
                && b > 0.0
                && a >= b
            {
                self.quotes += 1;
                return Ok(Some((m, (a + b) / 2.0)));
            }
        }
    }
}

/// A replay [`Feed`] with the reference instrument's book-ticker mids
/// merged in by receive time: before each batch of the replayed
/// instrument, every reference quote received strictly before that batch's
/// receive time is delivered as one batch of [`Event::Reference`] (both
/// files come from one recorder process and one monotonic clock).
pub struct ReferencedFeed<'a, R> {
    inner: &'a mut dyn Feed,
    lines: ReferenceLines<R>,
    peeked: Option<(u64, f64)>,
    held: Option<Vec<Stamped>>,
    exhausted: bool,
}
impl<'a, R: std::io::BufRead> ReferencedFeed<'a, R> {
    pub fn new(inner: &'a mut dyn Feed, lines: ReferenceLines<R>) -> Self {
        Self {
            inner,
            lines,
            peeked: None,
            held: None,
            exhausted: false,
        }
    }
}
impl<R: std::io::BufRead> Feed for ReferencedFeed<'_, R> {
    fn next_events(&mut self) -> Result<Option<Vec<Stamped>>> {
        if let Some(batch) = self.held.take() {
            return Ok(Some(batch));
        }
        let local_mid = if self.inner.valid() {
            self.inner.book().mid()
        } else {
            None
        };
        let Some(batch) = self.inner.next_events()? else {
            return Ok(None);
        };
        let Some(rx) = batch.first().map(|e| e.rx) else {
            return Ok(Some(batch));
        };
        let until = rx.saturating_mul(1_000_000);
        let mut quotes = Vec::new();
        loop {
            if self.peeked.is_none() && !self.exhausted {
                self.peeked = self.lines.next_quote()?;
                self.exhausted = self.peeked.is_none();
            }
            match self.peeked {
                Some((at, mid)) if at < until => {
                    quotes.push(Stamped {
                        t: 0,
                        rx: at / 1_000_000,
                        event: Event::Reference { mid, local_mid },
                    });
                    self.peeked = None;
                }
                _ => break,
            }
        }
        if quotes.is_empty() {
            return Ok(Some(batch));
        }
        self.held = Some(batch);
        Ok(Some(quotes))
    }
    fn book(&self) -> &Book {
        self.inner.book()
    }
    fn valid(&self) -> bool {
        self.inner.valid()
    }
    fn stats(&self) -> BTreeMap<String, u64> {
        let mut stats = self.inner.stats();
        stats.insert("reference_lines".into(), self.lines.lines);
        stats.insert("reference_quotes".into(), self.lines.quotes);
        stats
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mm_core::joint::adverse_selection::{GateBins, GateCell, GateTable};

    // The QueueEstimate cases of tools/market-census/tests/test_l2.py, on
    // the port (prices in ticks; rx = t unless stated).
    // Local signals read only what was received at or before the decision.
    #[test]
    fn local_signals_use_the_past_window() {
        let mut book = Book::default();
        book.set(1, 100, 10.0);
        book.set(-1, 101, 5.0);
        let mut l = LocalTrack::default();
        l.touch(1_000, &book);
        book.set(1, 100, 4.0);
        l.touch(1_300, &book);
        l.trade(1_350, -1, 2.0);
        l.trade(1_450, 1, 0.5);
        let q = LocalSignal::TouchQuantityChange { window_ms: 400 };
        // Bid at 1 400: 4 against 10 at 1 000.
        assert!((l.signal(q, 1, 1_400, 1.0).unwrap() + 0.6).abs() < 1e-12);
        // No history before the window start: unknown.
        assert_eq!(
            l.signal(
                LocalSignal::TouchQuantityChange { window_ms: 2_000 },
                1,
                1_400,
                1.0
            ),
            None
        );
        // Ask unchanged.
        assert_eq!(l.signal(q, -1, 1_400, 1.0), Some(0.0));
        // A moved touch is its own bin.
        book.set(1, 100, 0.0);
        book.set(1, 99, 3.0);
        l.touch(1_500, &book);
        assert!(l.signal(q, 1, 1_600, 1.0).unwrap().is_nan());
        let b = Bins {
            signal_edges: vec![-0.5, 0.5],
            ..bins()
        };
        assert_eq!(b.signal_bin(Some(f64::NAN)), Some(3));
        assert_eq!(b.signal_bin(Some(-0.6)), Some(0));
        // Taker sells of 2 hit a bid; the buy of 0.5 (at 1 450) is after 1 400.
        let f = LocalSignal::TakerFlow { window_ms: 100 };
        assert_eq!(l.signal(f, 1, 1_400, 2.0), Some(1.0));
        assert_eq!(l.signal(f, -1, 1_400, 2.0), Some(-1.0));
        // Over 200 ms both trades count: −(−2 + 0.5) for a bid; over 100 ms
        // the sell at 1 350 is out.
        let f2 = LocalSignal::TakerFlow { window_ms: 200 };
        assert_eq!(l.signal(f2, 1, 1_460, 1.0), Some(1.5));
        assert_eq!(l.signal(f, 1, 1_460, 1.0), Some(-0.5));
    }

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
            since_change_ms: vec![],
            signal_edges: vec![],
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
            units: None,
            from_ms: None,
            until_ms: None,
            reference_signal: None,
            local_signal: None,
            close_quantities: vec![],
            close_support_ticks: None,
            extra_order_lots: vec![],
            exit_probe_lots: vec![],
            record_orders: false,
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
            per_fill_horizons_s: vec![1.0],
            bootstrap_block_lengths: vec![1, 2],
            queue_models: vec![QueueModel::Estimate],
            units: None,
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
        assert!(r.caveats.iter().any(|c| c.contains("Hypothetical orders")));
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

    fn reference_line(m_ms: u64, bid: f64, ask: f64) -> String {
        serde_json::json!({"c": 2, "w": m_ms * 1_000_000, "m": m_ms * 1_000_000,
            "r": {"stream": "tstusdt@bookTicker", "data": {"e": "bookTicker", "s": "TSTUSDT",
            "b": format!("{bid:.2}"), "B": "1.0", "a": format!("{ask:.2}"), "A": "1.0"}}})
        .to_string()
    }

    // Reference book tickers are delivered before the first replayed batch
    // received after them (receive clock), each with the local mid as it
    // stood before that batch; the track's change and deviation signals.
    #[test]
    fn reference_quotes_are_merged_by_receive_time_with_causal_signals() {
        let lines = [
            line(
                snap(1, &[(10_000.0, 2.0)], &[(10_002.0, 2.0)], 1_000),
                1_000,
            ),
            line(delta(2, "buy", 9_999.0, 2.0, 1_500), 1_500),
        ];
        let quotes = [
            reference_line(900, 100.00, 100.02),
            reference_line(1_200, 99.98, 100.00),
            reference_line(1_500, 99.90, 99.92),
        ];
        let mut inner = KrakenFeed::new(std::io::Cursor::new(lines.join("\n")), S, 1.0).unwrap();
        let reference = ReferenceLines::new(std::io::Cursor::new(quotes.join("\n")), "TSTUSDT");
        let mut feed = ReferencedFeed::new(&mut inner, reference);
        let mut seen = Vec::new();
        while let Some(batch) = feed.next_events().unwrap() {
            for e in batch {
                seen.push((e.rx, e.event));
            }
        }
        let kinds: Vec<(u64, bool)> = seen
            .iter()
            .map(|(rx, e)| (*rx, matches!(e, Event::Reference { .. })))
            .collect();
        // 900 before the snapshot (1 000); 1 200 before the delta (1 500);
        // 1 500 is not strictly before the delta and is never delivered.
        assert_eq!(kinds[0], (900, true));
        assert_eq!(kinds[1], (1_000, false));
        assert_eq!(kinds[2], (1_200, true));
        assert_eq!(kinds[3].0, 1_500);
        assert!(!kinds[3].1);
        assert_eq!(seen.len(), 4);
        let Event::Reference { local_mid, .. } = seen[2].1 else {
            panic!()
        };
        assert_eq!(local_mid, Some(10_001.0));
        let mut track = ReferenceTrack::default();
        track.push(900, 100.01, Some(100.01));
        track.push(1_200, 99.99, Some(100.01));
        let change = track
            .signal(ReferenceSignal::Change { window_ms: 300 }, 1_200, None)
            .unwrap();
        assert!((change - (99.99 / 100.01 - 1.0) * 1e4).abs() < 1e-9);
        assert!(
            track
                .signal(ReferenceSignal::Change { window_ms: 1_000 }, 1_200, None)
                .is_none()
        );
        assert!(
            track
                .signal(ReferenceSignal::Deviation, 1_200, Some(100.01))
                .unwrap()
                < 0.0
        );
        assert!(track.mid_at(1_200 + REFERENCE_STALE_MS + 1).is_none());
    }

    #[test]
    fn the_block_bootstrap_brackets_the_mean() {
        let v: Vec<f64> = (0..100).map(|i| (i % 10) as f64).collect();
        let (lo, hi) = bootstrap_mean_95(&v, 1_000, 7).unwrap();
        assert!(lo < 4.5 && 4.5 < hi && hi - lo < 2.0, "{lo} {hi}");
        assert!(bootstrap_mean_95(&[1.0], 1_000, 7).is_none());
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

    // The circular block bootstrap on a series with long runs: one-value
    // blocks ignore the runs and give a narrower interval than long ones.
    #[test]
    fn longer_bootstrap_blocks_widen_the_interval_of_a_dependent_series() {
        let v: Vec<f64> = (0..120)
            .map(|i| if (i / 20) % 2 == 0 { 1.0 } else { -1.0 })
            .collect();
        let short = circular_block_bootstrap_95(&v, 1, 2_000, 3).unwrap();
        let long = circular_block_bootstrap_95(&v, 20, 2_000, 3).unwrap();
        assert!(
            long.1 - long.0 > 1.5 * (short.1 - short.0),
            "{short:?} {long:?}"
        );
        assert!(circular_block_bootstrap_95(&v, 61, 2_000, 3).is_none());
    }

    // An order resting when the book becomes unknown is assumed filled. The
    // part of those fills that adds to the position is closed at the worse
    // of the touch before and the book after, paying the taker fee; a fill
    // that flattens the position leaves nothing to close.
    #[test]
    fn blind_fills_are_charged_against_the_strategy() {
        let gap = || {
            serde_json::json!({"c": 1, "w": 2_000_000_000u64, "m": 2_000_000_000u64, "mk": "gap"})
                .to_string()
        };
        let mut o = paired_options();
        o.maker_fee_millibp = 0;
        o.taker_fee_millibp = 4_000;
        o.maximum_inventory_lots = 1.0;
        let run = |lines: Vec<String>, strategy: Strategy, gate: Option<&GateTable>| {
            let r = paired(
                std::io::Cursor::new(lines.join("\n")),
                &o,
                &[strategy],
                gate,
            )
            .unwrap();
            assert_eq!(r.taker_fee_millibp_assumed, 4_000);
            r.strategies[0].clone()
        };
        // Both sides resting from flat: both assumed filled, flat again.
        let fixed = run(
            vec![
                line(
                    snap(1, &[(10_000.0, 2.0)], &[(10_001.0, 2.0)], 1_000),
                    1_000,
                ),
                line(delta(2, "buy", 9_999.0, 2.0, 1_100), 1_100),
                gap(),
                line(snap(10, &[(9_990.0, 2.0)], &[(9_991.0, 2.0)], 3_000), 3_000),
            ],
            Strategy::FixedSpread,
            None,
        );
        assert_eq!((fixed.blind_fills, fixed.fills), (2, 0));
        assert!(fixed.final_inventory_lots.abs() < 1e-12);
        assert!((fixed.wealth_after_exit - 1.0).abs() < 1e-9, "{fixed:?}");
        // Long 1 from a measured fill; the ask is assumed filled blind and
        // flattens: bought 10000, sold 10001, nothing to close.
        let fixed = run(
            vec![
                line(
                    snap(1, &[(10_000.0, 2.0)], &[(10_001.0, 2.0)], 1_000),
                    1_000,
                ),
                line(delta(2, "buy", 9_998.0, 1.0, 1_010), 1_010),
                line(trade(1, "sell", 10_000.0, 5.0, 1_050), 1_050),
                line(delta(3, "buy", 9_997.0, 1.0, 1_100), 1_100),
                gap(),
                line(snap(10, &[(9_990.0, 2.0)], &[(9_992.0, 2.0)], 3_000), 3_000),
            ],
            Strategy::FixedSpread,
            None,
        );
        assert_eq!((fixed.fills, fixed.blind_fills), (1, 1));
        assert!(fixed.final_inventory_lots.abs() < 1e-12);
        assert!((fixed.wealth_after_exit - 1.0).abs() < 1e-9, "{fixed:?}");
        // Only the bid admitted: it is assumed filled blind and closed at
        // 9990 (the book after; worse than the 10000 touch before), 4 bp.
        let mut bid_only = gate(20_000);
        bid_only.cells.retain(|c| c.side > 0);
        let gated = run(
            vec![
                line(
                    snap(1, &[(10_000.0, 2.0)], &[(10_001.0, 2.0)], 1_000),
                    1_000,
                ),
                line(delta(2, "buy", 9_998.0, 1.0, 1_010), 1_010),
                gap(),
                line(
                    snap(10, &[(9_990.0, 2.0)], &[(10_001.0, 2.0)], 3_000),
                    3_000,
                ),
            ],
            Strategy::Gated,
            Some(&bid_only),
        );
        assert_eq!((gated.fills, gated.blind_fills), (0, 1));
        assert!(gated.final_inventory_lots.abs() < 1e-12, "{gated:?}");
        let expected = -10.0 - 9_990.0 * 4e-4;
        assert!(
            (gated.wealth_after_exit - expected).abs() < 1e-6,
            "{gated:?}"
        );
    }

    // The end of the replay closes a long by selling into the bids of the
    // last book (sweeping two levels), paying the taker fee.
    #[test]
    fn the_final_inventory_is_swept_at_the_taker_fee() {
        let lines = [
            line(
                snap(
                    1,
                    &[(10_000.0, 0.5), (9_998.0, 5.0)],
                    &[(10_002.0, 2.0)],
                    1_000,
                ),
                1_000,
            ),
            line(delta(2, "buy", 9_997.0, 1.0, 1_010), 1_010),
            line(trade(1, "sell", 9_999.0, 5.0, 1_050), 1_050),
            line(delta(3, "sell", 10_003.0, 2.0, 1_100), 1_100),
        ];
        let mut o = paired_options();
        o.maker_fee_millibp = 0;
        o.taker_fee_millibp = 4_000;
        let r = paired(
            std::io::Cursor::new(lines.join("\n")),
            &o,
            &[Strategy::FixedSpread],
            None,
        )
        .unwrap();
        let fixed = &r.strategies[0];
        assert_eq!(fixed.fills, 1);
        assert_eq!(fixed.final_inventory_lots, 1.0);
        // Bought 1 at 10000 (filled through); sells 0.5 at 10000 and 0.5 at
        // 9998 (average 9999, the 9997 level is not reached); fee 4 bp of 9999.
        let expected = -1.0 - 9_999.0 * 4e-4;
        assert!(
            (fixed.wealth_after_exit - expected).abs() < 1e-6,
            "{fixed:?}"
        );
        assert!(fixed.wealth_after_exit < fixed.marked_wealth);
    }

    // A real Binance DOGEUSDC excerpt through the production decoder: the
    // replay book is the canonical book after every record, the bridge to
    // the snapshot holds, and a removed diff invalidates the book.
    #[test]
    fn the_binance_feed_mirrors_the_production_book() {
        const DOGE: &str = include_str!(
            "../tests/fixtures/recorded/bn-20261113-03-r1794538881-DOGEUSDC-excerpt.ndjson"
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
                units.clone(),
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
        let mut o = sampling();
        o.until_ms = Some(3_000);
        let (samples, report) = sample(std::io::Cursor::new(text.clone()), &o).unwrap();
        assert!(samples.is_empty());
        assert_eq!(report.dropped_window, 1, "{report:?}");
        let mut o = sampling();
        o.from_ms = Some(1_500);
        let (samples, _) = sample(std::io::Cursor::new(text.clone()), &o).unwrap();
        assert!(samples.iter().all(|s| s.time_ns >= 1_500_000_000));
        let mut o = sampling();
        o.bins.since_change_ms = vec![100];
        let (samples, _) = sample(std::io::Cursor::new(text), &o).unwrap();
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
                    signal_bin: None,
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
