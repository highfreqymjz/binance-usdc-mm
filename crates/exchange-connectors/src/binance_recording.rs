//! Offline reader of a `tools/market-census/record_l2.py` Binance USD-M
//! recording (`--bn`): the `bn` source (`/public` connection: `depth@100ms`,
//! `bookTicker`, and the REST depth snapshots as `snapshot` markers) and
//! the `bm` source (`/market` connection: `aggTrade`, `markPrice@1s`),
//! written as two files (`bn-*.ndjson`, `bnm-*.ndjson`) by one recorder
//! process. Never connects, authenticates or sends.
//!
//! The two files are merged by the recorder's monotonic receive clock `m`
//! (one process, one clock), and only one symbol's messages are passed on,
//! as a production connection subscribed to that symbol alone would
//! receive them. Every message is handed over verbatim: book continuity
//! (`lastUpdateId` / `U` / `u` / `pu`, "How to manage a local order book
//! correctly") is decided by the production decoder
//! ([`crate::market::MarketAdapter`]) and the canonical book
//! (`mm_core::facts::Book`), not here. This reader only plays the part the
//! production stream worker and session play around them:
//!
//! - Depth frames (not book tickers) wait until a REST snapshot is in hand, as they wait in the
//!   socket while the production session fetches its snapshot after
//!   connecting. The recorder fetched one after each connection's first
//!   delta and after each `pu` gap; its `snapshot` marker plays the
//!   production fetch. Frames held meanwhile are delivered after it.
//! - After the book is invalidated (the caller reports it), production
//!   restarts the connection and fetches a new snapshot: frames are held
//!   again until the recorder's next snapshot of the symbol.
//! - Periodic snapshots that arrive while the book is valid are not used
//!   (production fetches none then); they are counted.
//! - A `disconnect` marker or a connection change of the `/public` source
//!   is a disconnect. A connection change or `disconnect` of the `/market`
//!   source, or an aggregate trade id that does not follow the previous
//!   one, is a market gap: trades were missed, the book is not touched.
//! - `stall`, `lag` and `clock_jump` markers are counted (receive times
//!   during them are late by the stall).
//!
//! Receive times are the recorder's monotonic `m` (as `training_export`
//! uses for Kraken; wall-clock nanoseconds would lose sub-microsecond
//! resolution as `f64` model seconds), made strictly increasing (a held
//! frame is delivered no earlier than the frame delivered before it).
use crate::Result;
use serde_json::Value;
use std::collections::{BTreeMap, VecDeque};

/// Which recorder source a line came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// `bn`: `/public` (depth, bookTicker, REST snapshots).
    Public,
    /// `bm`: `/market` (aggTrade, markPrice).
    Market,
}

/// What the reader hands the replay, in receive order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Record {
    /// One verbatim public message (a stream frame, or a REST depth
    /// snapshot body) received at `receive_ns`.
    Public {
        source: Source,
        raw: Vec<u8>,
        receive_ns: u64,
    },
    /// The `/public` connection ended: the book is unknown until the next
    /// snapshot.
    Disconnect { receive_ns: u64 },
    /// Trades of the symbol were missed (`/market` reconnect or an
    /// aggregate trade id gap). The book itself is not affected.
    MarketGap { receive_ns: u64, reason: String },
}

struct Raw {
    c: u64,
    w: u64,
    m: u64,
    marker: Option<Value>,
    data: Option<Vec<u8>>,
}

/// Lines of one source file of the symbol, cheaply filtered.
struct Lines<R> {
    reader: R,
    /// `"btcusdc@"`: data lines carry the stream name in lower case.
    stream_prefix: String,
    symbol: String,
    buffer: String,
    peeked: Option<Raw>,
    done: bool,
    lines: u64,
    foreign: u64,
    unparsable: u64,
    /// Re-time aggregate trades to their exchange trade time plus this
    /// lag (ns), through a reorder buffer ([`RETIME_WINDOW_NS`]).
    retime_ns: Option<u64>,
    heap: std::collections::BinaryHeap<std::cmp::Reverse<(u64, u64)>>,
    store: std::collections::HashMap<u64, Raw>,
    seq: u64,
    read_max_m: u64,
    eof: bool,
    /// Re-timed receive time of the last aggregate trade: trades keep
    /// their order (a later trade is never dated before an earlier one).
    last_trade_m: u64,
    pub retimed: u64,
}

/// Largest re-timing shift, and the reorder buffer's span.
pub const RETIME_WINDOW_NS: u64 = 2_000_000_000;

fn number_after(line: &str, key: &str) -> Option<u64> {
    let at = line.find(key)? + key.len();
    let rest = &line[at..];
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    rest[..end].parse().ok()
}

impl<R: std::io::BufRead> Lines<R> {
    fn new(reader: R, symbol: &str) -> Self {
        Self {
            reader,
            stream_prefix: format!("\"stream\":\"{}@", symbol.to_ascii_lowercase()),
            symbol: symbol.into(),
            buffer: String::new(),
            peeked: None,
            done: false,
            lines: 0,
            foreign: 0,
            unparsable: 0,
            retime_ns: None,
            heap: Default::default(),
            store: Default::default(),
            seq: 0,
            read_max_m: 0,
            eof: false,
            last_trade_m: 0,
            retimed: 0,
        }
    }
    /// The next line in (re-timed) receive order.
    fn next_raw(&mut self) -> Result<Option<Raw>> {
        let Some(lag) = self.retime_ns else {
            return self.parse();
        };
        loop {
            let head = self.heap.peek().map(|r| r.0.0);
            if self.eof || head.is_some_and(|h| self.read_max_m >= h + RETIME_WINDOW_NS) {
                let Some(std::cmp::Reverse((_, seq))) = self.heap.pop() else {
                    return Ok(None);
                };
                return Ok(self.store.remove(&seq));
            }
            match self.parse()? {
                None => self.eof = true,
                Some(mut raw) => {
                    self.read_max_m = self.read_max_m.max(raw.m);
                    if let Some(data) = &raw.data
                        && let Ok(text) = std::str::from_utf8(data)
                        && text.contains("\"e\":\"aggTrade\"")
                        && let Some(t_ms) = number_after(text, "\"T\":")
                    {
                        let due = t_ms.saturating_mul(1_000_000).saturating_add(lag);
                        let shift = raw.w.saturating_sub(due).min(RETIME_WINDOW_NS);
                        let m = raw
                            .m
                            .saturating_sub(shift)
                            .max(self.last_trade_m)
                            .min(raw.m);
                        self.retimed += u64::from(m < raw.m);
                        raw.m = m;
                        self.last_trade_m = m;
                    }
                    self.seq += 1;
                    self.heap.push(std::cmp::Reverse((raw.m, self.seq)));
                    self.store.insert(self.seq, raw);
                }
            }
        }
    }
    fn parse(&mut self) -> Result<Option<Raw>> {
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
            let line = self.buffer.trim_end();
            if line.is_empty() {
                continue;
            }
            // Data lines: {"c":..,"w":..,"m":..,"r":<verbatim>} (record_l2.encode_raw).
            if line.starts_with("{\"c\":")
                && let Some(at) = line.find(",\"r\":")
                && !line[..at].contains("\"mk\"")
            {
                let body = &line[at + 5..];
                let Some(body) = body.strip_suffix('}') else {
                    self.unparsable += 1;
                    continue;
                };
                let own = body.contains(&self.stream_prefix);
                // Connection-level replies ({"result":null,"id":1}) carry no
                // stream; the production session sees them too.
                let reply = !body.contains("\"stream\":");
                if !own && !reply {
                    self.foreign += 1;
                    continue;
                }
                let (Some(c), Some(w), Some(m)) = (
                    number_after(line, "\"c\":"),
                    number_after(line, "\"w\":"),
                    number_after(line, "\"m\":"),
                ) else {
                    self.unparsable += 1;
                    continue;
                };
                return Ok(Some(Raw {
                    c,
                    w,
                    m,
                    marker: None,
                    data: Some(body.as_bytes().to_vec()),
                }));
            }
            let Ok(v) = serde_json::from_str::<Value>(line) else {
                // A truncated final line of a killed recorder.
                self.unparsable += 1;
                continue;
            };
            if v.get("mk").is_none() {
                self.unparsable += 1;
                continue;
            }
            // A snapshot of another symbol is foreign.
            if v["mk"] == "snapshot" && v["s"].as_str() != Some(self.symbol.as_str()) {
                self.foreign += 1;
                continue;
            }
            let (Some(c), Some(w), Some(m)) = (v["c"].as_u64(), v["w"].as_u64(), v["m"].as_u64())
            else {
                self.unparsable += 1;
                continue;
            };
            return Ok(Some(Raw {
                c,
                w,
                m,
                marker: Some(v),
                data: None,
            }));
        }
    }
    fn peek(&mut self) -> Result<Option<&Raw>> {
        if self.peeked.is_none() && !self.done {
            self.peeked = self.next_raw()?;
            if self.peeked.is_none() {
                self.done = true;
            }
        }
        Ok(self.peeked.as_ref())
    }
}

/// Counts of what the reader saw and did.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct ReaderReport {
    pub lines: BTreeMap<String, u64>,
    pub markers: BTreeMap<String, u64>,
    pub snapshots_used: u64,
    pub snapshots_unused_while_valid: u64,
    pub frames_held_dropped: u64,
    pub disconnects: u64,
    pub market_gaps: u64,
}

/// Merged, symbol-filtered records of one recording, delivered under the
/// production snapshot discipline (module documentation).
pub struct Reader<P, M> {
    public: Lines<P>,
    market: Lines<M>,
    last_receive_ns: u64,
    awaiting: bool,
    held: VecDeque<(Vec<u8>, u64)>,
    flushing: bool,
    maximum_held: usize,
    public_connection: Option<u64>,
    market_connection: Option<u64>,
    last_aggregate_id: Option<u64>,
    pending: VecDeque<Record>,
    pub report: ReaderReport,
}

impl<P: std::io::BufRead, M: std::io::BufRead> Reader<P, M> {
    pub fn new(public: P, market: M, symbol: &str) -> Self {
        Self {
            public: Lines::new(public, symbol),
            market: Lines::new(market, symbol),
            last_receive_ns: 0,
            awaiting: true,
            held: VecDeque::new(),
            flushing: false,
            maximum_held: 200_000,
            public_connection: None,
            market_connection: None,
            last_aggregate_id: None,
            pending: VecDeque::new(),
            report: ReaderReport::default(),
        }
    }
    /// Re-time the `/market` aggregate trades to their exchange trade time
    /// (`T`) plus `lag_ns` on the recorder clock, instead of their receive
    /// time (offline research: the trade stream arrives ~150 ms after the
    /// book ticker of the same trade). Shifts are at most
    /// [`RETIME_WINDOW_NS`]; nothing is ever moved later.
    pub fn with_market_retime(mut self, lag_ns: u64) -> Self {
        self.market.retime_ns = Some(lag_ns);
        self
    }
    pub fn market_retimed(&self) -> u64 {
        self.market.retimed
    }
    fn clock(&mut self, _w: u64, m: u64) -> u64 {
        m
    }
    fn stamp(&mut self, at: u64) -> u64 {
        let t = at.max(self.last_receive_ns + 1);
        self.last_receive_ns = t;
        t
    }
    fn count_marker(&mut self, source: Source, name: &str) {
        let s = match source {
            Source::Public => "bn",
            Source::Market => "bm",
        };
        *self
            .report
            .markers
            .entry(format!("{s}:{name}"))
            .or_default() += 1;
    }
    fn finish_counts(&mut self) {
        for (name, l) in [
            (
                "bn",
                (
                    self.public.lines,
                    self.public.foreign,
                    self.public.unparsable,
                ),
            ),
            (
                "bm",
                (
                    self.market.lines,
                    self.market.foreign,
                    self.market.unparsable,
                ),
            ),
        ] {
            self.report.lines.insert(format!("{name}:lines"), l.0);
            self.report
                .lines
                .insert(format!("{name}:other_symbols"), l.1);
            self.report.lines.insert(format!("{name}:unparsable"), l.2);
        }
        if self.market.retime_ns.is_some() {
            self.report
                .lines
                .insert("bm:retimed_trades".into(), self.market.retimed);
        }
    }
    /// The next record. `book_invalid`: whether the caller's book is
    /// invalid after the previous record (it then waits for a snapshot).
    pub fn next(&mut self, book_invalid: bool) -> Result<Option<Record>> {
        if book_invalid && !self.awaiting {
            self.awaiting = true;
            self.flushing = false;
        }
        if let Some(r) = self.pending.pop_front() {
            return Ok(Some(r));
        }
        if self.flushing && !self.awaiting {
            if let Some((raw, at)) = self.held.pop_front() {
                let receive_ns = self.stamp(at);
                return Ok(Some(Record::Public {
                    source: Source::Public,
                    raw,
                    receive_ns,
                }));
            }
            self.flushing = false;
        }
        loop {
            let take_public = match (self.public.peek()?, self.market.peek()?) {
                (None, None) => {
                    self.finish_counts();
                    return Ok(None);
                }
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (Some(p), Some(m)) => p.m <= m.m,
            };
            let (source, raw) = if take_public {
                (Source::Public, self.public.peeked.take().expect("peeked"))
            } else {
                (Source::Market, self.market.peeked.take().expect("peeked"))
            };
            self.line(source, raw)?;
            if let Some(r) = self.pending.pop_front() {
                return Ok(Some(r));
            }
        }
    }
    /// Queues the records of one line on `pending`.
    fn line(&mut self, source: Source, raw: Raw) -> Result<()> {
        let at = self.clock(raw.w, raw.m);
        // A connection change without a disconnect marker ends the old one.
        let previous = match source {
            Source::Public => &mut self.public_connection,
            Source::Market => &mut self.market_connection,
        };
        // Only messages and snapshots name the live connection; markers
        // such as `reconnect_wait` still carry the old one.
        let names =
            raw.marker.is_none() || raw.marker.as_ref().is_some_and(|m| m["mk"] == "snapshot");
        let changed = names && raw.c != 0 && previous.is_some_and(|c| c != raw.c);
        if names && raw.c != 0 {
            *previous = Some(raw.c);
        }
        if changed {
            let r = self.lost(source, at, "connection_changed");
            self.pending.push_back(r);
            match source {
                Source::Public => self.public_connection = Some(raw.c),
                Source::Market => self.market_connection = Some(raw.c),
            }
        }
        if let Some(marker) = &raw.marker {
            let name = marker["mk"].as_str().unwrap_or_default().to_owned();
            self.count_marker(source, &name);
            match (source, name.as_str()) {
                (_, "disconnect" | "crashed" | "clock_jump") => {
                    let r = self.lost(source, at, &name);
                    self.pending.push_back(r);
                }
                (Source::Public, "snapshot") => {
                    if !self.awaiting {
                        self.report.snapshots_unused_while_valid += 1;
                        return Ok(());
                    }
                    let body = marker["body"].as_str().ok_or("snapshot body missing")?;
                    let sm = marker["sm"].as_u64().unwrap_or(raw.m);
                    let sw = marker["sw"].as_u64().unwrap_or(raw.w);
                    let fetched = self.clock(sw, sm);
                    self.report.snapshots_used += 1;
                    self.awaiting = false;
                    self.flushing = true;
                    let receive_ns = self.stamp(fetched);
                    self.pending.push_back(Record::Public {
                        source,
                        raw: body.as_bytes().to_vec(),
                        receive_ns,
                    });
                }
                _ => {}
            }
            return Ok(());
        }
        let data = raw.data.ok_or("data line without message")?;
        match source {
            // Only depth needs the snapshot: book tickers are delivered as
            // they arrive, as a production connection delivers them while
            // its snapshot is fetched.
            Source::Public if data_is_depth(&data) => {
                if self.awaiting || self.flushing {
                    if self.held.len() >= self.maximum_held {
                        self.held.pop_front();
                        self.report.frames_held_dropped += 1;
                    }
                    self.held.push_back((data, at));
                    return Ok(());
                }
            }
            Source::Public => {}
            Source::Market => {
                if let Some(id) = aggregate_id(&data) {
                    let gap = self.last_aggregate_id.is_some_and(|l| id != l + 1);
                    if self.last_aggregate_id.is_none_or(|l| id > l) {
                        self.last_aggregate_id = Some(id);
                    }
                    if gap {
                        self.report.market_gaps += 1;
                        let receive_ns = self.stamp(at);
                        self.pending.push_back(Record::MarketGap {
                            receive_ns,
                            reason: "aggregate_trade_id_gap".into(),
                        });
                    }
                }
            }
        }
        let receive_ns = self.stamp(at);
        self.pending.push_back(Record::Public {
            source,
            raw: data,
            receive_ns,
        });
        Ok(())
    }
    fn lost(&mut self, source: Source, at: u64, reason: &str) -> Record {
        let receive_ns = self.stamp(at);
        match source {
            Source::Public => {
                self.awaiting = true;
                self.flushing = false;
                self.held.clear();
                self.public_connection = None;
                self.report.disconnects += 1;
                Record::Disconnect { receive_ns }
            }
            Source::Market => {
                self.report.market_gaps += 1;
                // Ids restart being checked on the new connection.
                self.last_aggregate_id = None;
                self.market_connection = None;
                Record::MarketGap {
                    receive_ns,
                    reason: reason.into(),
                }
            }
        }
    }
}

fn data_is_depth(raw: &[u8]) -> bool {
    std::str::from_utf8(raw).is_ok_and(|t| t.contains("\"e\":\"depthUpdate\""))
}

/// The book tickers of a reference instrument (for example the same coin's
/// USDT perpetual) in a `/public` recording file, in file order: each
/// `(raw frame, receive_ns)`, the frame as the stream delivered it (the
/// line's `r`) and the recorder's monotonic receive clock (`m`, the clock
/// [`Reader`] stamps records with). Everything else is skipped. Feeds
/// `Session::reference_at` (the `xdev` observation) in offline replays.
pub struct ReferenceTickers<R> {
    reader: R,
    prefix: String,
    buffer: String,
    pub frames: u64,
}
impl<R: std::io::BufRead> ReferenceTickers<R> {
    pub fn new(reader: R, symbol: &str) -> Self {
        Self {
            reader,
            prefix: format!("\"stream\":\"{}@bookTicker\"", symbol.to_ascii_lowercase()),
            buffer: String::new(),
            frames: 0,
        }
    }
    pub fn next(&mut self) -> Result<Option<(Vec<u8>, u64)>> {
        loop {
            self.buffer.clear();
            let n = self
                .reader
                .read_line(&mut self.buffer)
                .map_err(|e| e.to_string())?;
            if n == 0 {
                return Ok(None);
            }
            if !self.buffer.contains(&self.prefix) {
                continue;
            }
            let v: Value =
                serde_json::from_str(&self.buffer).map_err(|_| "invalid reference line")?;
            let (Some(m), Some(r)) = (v["m"].as_u64(), v.get("r")) else {
                continue;
            };
            self.frames += 1;
            return Ok(Some((serde_json::to_vec(r).map_err(|e| e.to_string())?, m)));
        }
    }
}

/// `a` of an `aggTrade` frame (`None` for any other message).
fn aggregate_id(raw: &[u8]) -> Option<u64> {
    let text = std::str::from_utf8(raw).ok()?;
    if !text.contains("\"e\":\"aggTrade\"") {
        return None;
    }
    number_after(text, "\"a\":")
}

/// The identity an offline replay decoder is built with (no account).
pub fn identity(symbol: &str) -> mm_core::joint::identity::Identity {
    mm_core::joint::identity::Identity {
        venue: crate::Venue::Binance.name().into(),
        account: "offline-replay".into(),
        instrument: symbol.into(),
        settlement_currency: "USDC".into(),
        rules_version: 1,
        model_version: 1,
        mandate_version: 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(c: u64, m: u64, body: &str) -> String {
        format!(
            "{{\"c\":{c},\"w\":{},\"m\":{m},\"r\":{body}}}",
            1_000_000_000 + m
        )
    }
    fn snapshot(c: u64, m: u64, symbol: &str, body: &str) -> String {
        serde_json::json!({"c": c, "w": 1_000_000_000 + m, "m": m, "mk": "snapshot", "s": symbol,
            "sw": 1_000_000_000 + m, "sm": m, "body": body})
        .to_string()
    }
    fn depth(symbol: &str, first: u64, last: u64, parent: u64) -> String {
        format!(
            "{{\"stream\":\"{}@depth@100ms\",\"data\":{{\"e\":\"depthUpdate\",\"E\":1,\"T\":1,\"s\":\"{symbol}\",\"U\":{first},\"u\":{last},\"pu\":{parent},\"b\":[],\"a\":[]}}}}",
            symbol.to_ascii_lowercase()
        )
    }
    fn trade(symbol: &str, id: u64) -> String {
        format!(
            "{{\"stream\":\"{}@aggTrade\",\"data\":{{\"e\":\"aggTrade\",\"E\":1,\"a\":{id},\"s\":\"{symbol}\",\"p\":\"1.0\",\"q\":\"1\",\"f\":1,\"l\":1,\"T\":1,\"m\":true}}}}",
            symbol.to_ascii_lowercase()
        )
    }
    fn all(public: &[String], market: &[String]) -> Vec<Record> {
        let mut r = Reader::new(
            std::io::Cursor::new(public.join("\n")),
            std::io::Cursor::new(market.join("\n")),
            "DOGEUSDC",
        );
        let mut out = vec![];
        while let Some(x) = r.next(false).unwrap() {
            out.push(x);
        }
        out
    }
    fn kind(r: &Record) -> String {
        match r {
            Record::Public { source, raw, .. } => {
                let text = String::from_utf8_lossy(raw);
                let what = if text.contains("lastUpdateId") {
                    "snapshot"
                } else if text.contains("depthUpdate") {
                    "depth"
                } else if text.contains("aggTrade") {
                    "trade"
                } else {
                    "other"
                };
                format!("{source:?}:{what}")
            }
            Record::Disconnect { .. } => "disconnect".into(),
            Record::MarketGap { reason, .. } => format!("gap:{reason}"),
        }
    }

    // Depth waits for the snapshot and is delivered after it in order; the
    // two files are merged by `m`; other symbols are skipped; receive
    // times strictly increase.
    #[test]
    fn depth_waits_for_the_snapshot_and_the_files_merge_by_receive_clock() {
        let public = [
            data(1, 10, &depth("DOGEUSDC", 5, 7, 4)),
            data(1, 11, &depth("BTCUSDC", 5, 7, 4)),
            snapshot(1, 30, "BTCUSDC", "{\"lastUpdateId\":1}"),
            snapshot(
                1,
                40,
                "DOGEUSDC",
                "{\"lastUpdateId\":6,\"bids\":[],\"asks\":[]}",
            ),
            data(1, 50, &depth("DOGEUSDC", 8, 9, 7)),
        ];
        let market = [
            data(1, 20, &trade("DOGEUSDC", 100)),
            data(1, 45, &trade("DOGEUSDC", 101)),
        ];
        let r = all(&public, &market);
        let kinds: Vec<String> = r.iter().map(kind).collect();
        assert_eq!(
            kinds,
            [
                "Market:trade",
                "Public:snapshot",
                "Public:depth",
                "Market:trade",
                "Public:depth"
            ]
        );
        let times: Vec<u64> = r
            .iter()
            .map(|x| match x {
                Record::Public { receive_ns, .. } => *receive_ns,
                _ => 0,
            })
            .collect();
        assert!(times.windows(2).all(|w| w[0] < w[1]), "{times:?}");
    }

    // A disconnect drops the held frames and waits for a new snapshot; a
    // periodic snapshot while valid is not used; an aggregate id gap and a
    // market reconnect are market gaps.
    #[test]
    fn disconnects_snapshots_and_trade_gaps() {
        let disconnect =
            serde_json::json!({"c": 1, "w": 1, "m": 60, "mk": "disconnect"}).to_string();
        let public = [
            snapshot(1, 10, "DOGEUSDC", "{\"lastUpdateId\":6}"),
            data(1, 20, &depth("DOGEUSDC", 7, 9, 6)),
            snapshot(1, 30, "DOGEUSDC", "{\"lastUpdateId\":9}"),
            disconnect,
            data(2, 70, &depth("DOGEUSDC", 20, 21, 19)),
            snapshot(2, 80, "DOGEUSDC", "{\"lastUpdateId\":20}"),
        ];
        let market = [
            data(1, 15, &trade("DOGEUSDC", 1)),
            data(1, 25, &trade("DOGEUSDC", 3)),
            data(2, 75, &trade("DOGEUSDC", 9)),
        ];
        let mut reader = Reader::new(
            std::io::Cursor::new(public.join("\n")),
            std::io::Cursor::new(market.join("\n")),
            "DOGEUSDC",
        );
        let mut kinds = vec![];
        while let Some(x) = reader.next(false).unwrap() {
            kinds.push(kind(&x));
        }
        assert_eq!(
            kinds,
            [
                "Public:snapshot",
                "Market:trade",
                "Public:depth",
                "gap:aggregate_trade_id_gap",
                "Market:trade",
                "disconnect",
                "gap:connection_changed",
                "Market:trade",
                "Public:snapshot",
                "Public:depth"
            ]
        );
        assert_eq!(reader.report.snapshots_unused_while_valid, 1);
        assert_eq!(reader.report.snapshots_used, 2);
    }

    // After the caller reports an invalid book, depth is held until the
    // next snapshot of the symbol.
    #[test]
    fn an_invalid_book_waits_for_the_next_snapshot() {
        let public = [
            snapshot(1, 10, "DOGEUSDC", "{\"lastUpdateId\":6}"),
            data(1, 20, &depth("DOGEUSDC", 7, 9, 6)),
            data(1, 30, &depth("DOGEUSDC", 12, 13, 11)),
            data(1, 40, &depth("DOGEUSDC", 14, 15, 13)),
            snapshot(1, 50, "DOGEUSDC", "{\"lastUpdateId\":14}"),
        ];
        let mut reader = Reader::new(
            std::io::Cursor::new(public.join("\n")),
            std::io::Cursor::new(String::new()),
            "DOGEUSDC",
        );
        let mut kinds = vec![];
        let mut invalid = false;
        while let Some(x) = reader.next(invalid).unwrap() {
            // The caller's book breaks on the second delta (pu gap).
            invalid = matches!(&x, Record::Public { raw, .. } if String::from_utf8_lossy(raw).contains("\"U\":12"));
            kinds.push(kind(&x));
        }
        assert_eq!(
            kinds,
            [
                "Public:snapshot",
                "Public:depth",
                "Public:depth",
                "Public:snapshot",
                "Public:depth"
            ]
        );
    }

    // Book tickers are not held for the snapshot (only depth is).
    #[test]
    fn book_tickers_pass_while_depth_waits() {
        let ticker = "{\"stream\":\"dogeusdc@bookTicker\",\"data\":{\"e\":\"bookTicker\",\"u\":5,\"s\":\"DOGEUSDC\",\"b\":\"1.0\",\"B\":\"1\",\"a\":\"1.1\",\"A\":\"1\"}}";
        let public = [
            data(1, 10, &depth("DOGEUSDC", 5, 7, 4)),
            data(1, 20, ticker),
            snapshot(1, 30, "DOGEUSDC", "{\"lastUpdateId\":6}"),
        ];
        let kinds: Vec<String> = all(&public, &[]).iter().map(kind).collect();
        assert_eq!(kinds, ["Public:other", "Public:snapshot", "Public:depth"]);
    }
}
