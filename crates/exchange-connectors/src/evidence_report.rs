//! Offline, read-only data-quality report of one evidence WAL: segment 0,
//! the sealed segments in place and those in `archive/`, in chain order.
//!
//! The hash chain is verified within and across files (a missing segment is
//! named, never bridged silently; a compressed or renamed one is listed as
//! not read). Over the records it reports: counts by record variant, source
//! (`Input.kind`) and message type; connections and every disconnect
//! reason; book sequence continuity (Kraken `seq` + 1; Binance snapshot
//! bridge `U <= lastUpdateId <= u`, then `pu` = previous `u`); snapshots;
//! whether the receive clock is monotonic; the exchange timestamp minus the
//! receive time; per data category (book, top of book, trade, mark,
//! reference) the longest silence and the message-rate quantiles; faults
//! and stops.
//!
//! `receive_ns` is the service's monotonic clock (it continues across
//! resumes and does not run while the host sleeps), not wall time, so the
//! exchange-minus-receive offset has an unknown constant in it. The report
//! therefore gives the latency above its own floor (the 0.1st percentile
//! latency of each run between stops): the transit and queueing jitter, not
//! the absolute delay.
use crate::{Result, Venue};
use mm_core::journal::{FileReader, Format, hex};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

pub struct Options {
    pub wal: PathBuf,
    pub venue: Venue,
    pub symbol: String,
    pub maximum_record_bytes: usize,
}

/// The JSON report; `chain.verified` false means damage was found.
#[derive(Debug, Clone, Serialize)]
#[serde(transparent)]
pub struct Report(pub Value);
impl Report {
    pub fn verified(&self) -> bool {
        self.0["chain"]["verified"] == true
    }
    pub fn summary(&self) -> Vec<String> {
        self.0["summary"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|l| l.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// Positions kept per list; counts stay exact.
const LIST: usize = 200;

struct Segment {
    index: u64,
    path: PathBuf,
    location: &'static str,
}

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// `name.segNNNNNN` → index; anything after the digits is another form.
fn segment_index(file: &str, name: &str) -> Option<(u64, bool)> {
    let rest = file.strip_prefix(name)?.strip_prefix(".seg")?;
    let digits_end = rest
        .bytes()
        .position(|b| !b.is_ascii_digit())
        .unwrap_or(rest.len());
    if digits_end < 6 {
        return None;
    }
    let index = rest[..digits_end].parse().ok()?;
    Some((index, digits_end == rest.len()))
}

fn discover(wal: &Path) -> Result<(Vec<Segment>, Vec<PathBuf>)> {
    let name = wal
        .file_name()
        .ok_or("evidence WAL path has no file name")?
        .to_string_lossy()
        .into_owned();
    let parent = match wal.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    if !wal.is_file() {
        return Err(format!("{} is not a file", wal.display()));
    }
    let mut found: BTreeMap<u64, Segment> = BTreeMap::new();
    found.insert(
        0,
        Segment {
            index: 0,
            path: wal.to_path_buf(),
            location: "in_place",
        },
    );
    let mut not_read = Vec::new();
    for (dir, location) in [
        (parent.clone(), "in_place"),
        (parent.join("archive"), "archive"),
    ] {
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(err(e)),
        };
        let mut names: Vec<_> = entries
            .map(|e| e.map(|e| e.file_name().to_string_lossy().into_owned()))
            .collect::<std::result::Result<_, _>>()
            .map_err(err)?;
        names.sort();
        for file in names {
            let Some((index, exact)) = segment_index(&file, &name) else {
                continue;
            };
            let path = dir.join(&file);
            if !exact || index == 0 || found.contains_key(&index) {
                // Compressed, renamed, a rotation temporary or a second copy.
                not_read.push(path);
                continue;
            }
            found.insert(
                index,
                Segment {
                    index,
                    path,
                    location,
                },
            );
        }
    }
    Ok((found.into_values().collect(), not_read))
}

/// Segment files of one evidence WAL in chain order, for an offline reader
/// that must see every record: a missing segment, or one only present
/// compressed or renamed, is refused rather than bridged.
pub(crate) fn segments(wal: &Path) -> Result<Vec<PathBuf>> {
    let (found, not_read) = discover(wal)?;
    if let Some(path) = not_read.first() {
        return Err(format!(
            "{}: segment not readable in place (compressed, renamed or duplicated); restore it first",
            path.display()
        ));
    }
    for (i, s) in found.iter().enumerate() {
        if s.index != i as u64 {
            return Err(format!("evidence WAL segment {i} missing"));
        }
    }
    Ok(found.into_iter().map(|s| s.path).collect())
}

#[derive(Default)]
struct Histogram(BTreeMap<i64, u64>);
impl Histogram {
    fn add(&mut self, key: i64, n: u64) {
        *self.0.entry(key).or_default() += n;
    }
    fn total(&self) -> u64 {
        self.0.values().sum()
    }
    fn quantile(&self, q: f64) -> Option<i64> {
        let n = self.total();
        if n == 0 {
            return None;
        }
        let rank = ((n as f64 * q).ceil() as u64).clamp(1, n);
        let mut seen = 0;
        for (k, c) in &self.0 {
            seen += c;
            if seen >= rank {
                return Some(*k);
            }
        }
        self.0.keys().next_back().copied()
    }
}

#[derive(Default)]
struct Category {
    messages: u64,
    last_ns: Option<u64>,
    longest_gap_ns: u64,
    longest_after_sequence: Option<u64>,
    last_sequence: Option<u64>,
    per_second: BTreeMap<u64, u64>,
}
impl Category {
    fn see(&mut self, ns: u64, sequence: u64) {
        self.messages += 1;
        if let Some(last) = self.last_ns
            && ns.saturating_sub(last) > self.longest_gap_ns
        {
            self.longest_gap_ns = ns - last;
            self.longest_after_sequence = self.last_sequence;
        }
        self.last_sequence = Some(sequence);
        self.last_ns = Some(ns);
        *self.per_second.entry(ns / 1_000_000_000).or_default() += 1;
    }
}

const CATEGORIES: [&str; 5] = ["book", "top_of_book", "trade", "mark", "reference"];

enum BookState {
    NeedSnapshot,
    Kraken(u64),
    Binance { last: u64, bridged: bool },
}

#[derive(Default)]
struct Book {
    snapshots: u64,
    deltas: u64,
    gaps: u64,
    gap_list: Vec<Value>,
    before_snapshot: u64,
    stale_dropped: u64,
    bridge_failures: u64,
}

struct Analysis {
    venue: Venue,
    symbol: String,
    total: u64,
    by_variant: BTreeMap<String, u64>,
    by_source: BTreeMap<String, u64>,
    by_type: BTreeMap<String, u64>,
    first_ns: Option<u64>,
    last_ns: Option<u64>,
    exchange_range: Option<(u64, u64)>,
    previous_ns: Option<u64>,
    decreases: u64,
    equal: u64,
    first_decreases: Vec<Value>,
    session_open: bool,
    connection: Option<u64>,
    sessions: u64,
    disconnects: u64,
    disconnect_reasons: BTreeMap<String, u64>,
    disconnect_list: Vec<Value>,
    book: Book,
    book_state: BookState,
    /// Exchange minus receive, 0.1 ms bins, one histogram per run.
    offsets: Vec<Histogram>,
    exchange_frames: u64,
    categories: BTreeMap<&'static str, Category>,
    faults: u64,
    fault_reasons: BTreeMap<String, u64>,
    fault_list: Vec<Value>,
    stops: Vec<Value>,
}

/// What one public message is, by the venue's own fields.
struct Message {
    kind: String,
    categories: Vec<&'static str>,
    exchange_ms: Option<u64>,
    book: Option<BookMessage>,
}
enum BookMessage {
    Snapshot(u64),
    Kraken(u64),
    Binance { first: u64, last: u64, parent: u64 },
}

fn present(v: &Value) -> bool {
    !v.is_null() && v.as_str() != Some("")
}

fn classify(venue: Venue, v: &Value) -> Message {
    let mut m = Message {
        kind: "unknown".into(),
        categories: Vec::new(),
        exchange_ms: None,
        book: None,
    };
    match venue {
        Venue::Binance => {
            if let Some(event) = v.get("event").and_then(Value::as_str) {
                m.kind = format!("event:{event}");
                return m;
            }
            let feed = v.get("feed").and_then(Value::as_str).unwrap_or("unknown");
            m.kind = feed.into();
            match feed {
                "book_snapshot" | "book" => {
                    m.categories.push("book");
                    m.exchange_ms = v["timestamp"].as_u64();
                    m.book = v["seq"].as_u64().map(|s| {
                        if feed == "book" {
                            BookMessage::Kraken(s)
                        } else {
                            BookMessage::Snapshot(s)
                        }
                    });
                }
                "trade" => {
                    m.categories.push("trade");
                    m.exchange_ms = v["time"].as_u64();
                }
                "trade_snapshot" => m.categories.push("trade"),
                "ticker" => {
                    if present(&v["markPrice"]) {
                        m.categories.push("mark");
                    }
                    if present(&v["index"]) {
                        m.categories.push("reference");
                    }
                    m.exchange_ms = v["time"].as_u64();
                }
                _ => {}
            }
        }
        Venue::Binance => {
            let d = v.get("data").unwrap_or(v);
            if let Some(id) = d.get("lastUpdateId").and_then(Value::as_u64) {
                m.kind = "snapshot".into();
                m.categories.push("book");
                m.book = Some(BookMessage::Snapshot(id));
                m.exchange_ms = d["E"].as_u64();
                return m;
            }
            m.exchange_ms = d["E"].as_u64();
            let event = d.get("e").and_then(Value::as_str);
            match event {
                Some("depthUpdate") => {
                    m.categories.push("book");
                    if let (Some(first), Some(last), Some(parent)) =
                        (d["U"].as_u64(), d["u"].as_u64(), d["pu"].as_u64())
                    {
                        m.book = Some(BookMessage::Binance {
                            first,
                            last,
                            parent,
                        });
                    }
                }
                Some("aggTrade") => m.categories.push("trade"),
                Some("markPriceUpdate") => {
                    if present(&d["p"]) {
                        m.categories.push("mark");
                    }
                    if present(&d["i"]) {
                        m.categories.push("reference");
                    }
                }
                Some("bookTicker") => m.categories.push("top_of_book"),
                None if d.get("u").is_some_and(Value::is_u64)
                    && d.get("s").is_some_and(Value::is_string) =>
                {
                    m.categories.push("top_of_book");
                    m.kind = "bookTicker".into();
                    return m;
                }
                _ => {}
            }
            m.kind = event.unwrap_or("unknown").into();
        }
    }
    m
}

impl Analysis {
    fn new(venue: Venue, symbol: &str) -> Self {
        Self {
            venue,
            symbol: symbol.into(),
            total: 0,
            by_variant: BTreeMap::new(),
            by_source: BTreeMap::new(),
            by_type: BTreeMap::new(),
            first_ns: None,
            last_ns: None,
            exchange_range: None,
            previous_ns: None,
            decreases: 0,
            equal: 0,
            first_decreases: Vec::new(),
            session_open: false,
            connection: None,
            sessions: 0,
            disconnects: 0,
            disconnect_reasons: BTreeMap::new(),
            disconnect_list: Vec::new(),
            book: Book::default(),
            book_state: BookState::NeedSnapshot,
            offsets: vec![Histogram::default()],
            exchange_frames: 0,
            categories: CATEGORIES
                .iter()
                .map(|c| (*c, Category::default()))
                .collect(),
            faults: 0,
            fault_reasons: BTreeMap::new(),
            fault_list: Vec::new(),
            stops: Vec::new(),
        }
    }

    fn record(&mut self, sequence: u64, payload: &Value) -> Result<()> {
        self.total += 1;
        let (variant, body) = match payload.as_object() {
            Some(o) if o.len() == 1 => {
                let (k, v) = o.iter().next().ok_or("empty record")?;
                (k.as_str(), v)
            }
            _ => ("unknown", payload),
        };
        *self.by_variant.entry(variant.into()).or_default() += 1;
        match variant {
            "Input" => self.input(sequence, body)?,
            "Fault" => {
                self.faults += 1;
                let reason = body["reason"].as_str().unwrap_or("").to_owned();
                if self.fault_list.len() < LIST {
                    self.fault_list.push(json!({"wal_sequence": sequence, "private": body["private"], "reason": reason}));
                }
                *self.fault_reasons.entry(reason).or_default() += 1;
            }
            "Stopped" => {
                self.stops
                    .push(json!({"wal_sequence": sequence, "clean": body["clean"]}));
                self.session_open = false;
                self.book_state = BookState::NeedSnapshot;
                self.offsets.push(Histogram::default());
            }
            _ => {}
        }
        Ok(())
    }

    fn input(&mut self, sequence: u64, r: &Value) -> Result<()> {
        if r["venue"].as_str() != Some(self.venue.name())
            || r["symbol"].as_str() != Some(&self.symbol)
        {
            return Err(format!(
                "evidence WAL identity mismatch at record {sequence}: {} {} is not {} {}",
                r["venue"],
                r["symbol"],
                self.venue.name(),
                self.symbol
            ));
        }
        let ns = r["receive_ns"].as_u64().ok_or("Input without receive_ns")?;
        let connection = r["connection"].as_u64().unwrap_or(0);
        let kind = r["kind"].as_str().unwrap_or("unknown").to_owned();
        *self.by_source.entry(kind.clone()).or_default() += 1;
        // Earliest and latest receive time (the order is checked below).
        self.first_ns = Some(self.first_ns.map_or(ns, |f| f.min(ns)));
        self.last_ns = Some(self.last_ns.map_or(ns, |l| l.max(ns)));
        if let Some(previous) = self.previous_ns {
            if ns < previous {
                self.decreases += 1;
                if self.first_decreases.len() < 20 {
                    self.first_decreases.push(json!({"wal_sequence": sequence, "previous_ns": previous, "receive_ns": ns}));
                }
            } else if ns == previous {
                self.equal += 1;
            }
        }
        self.previous_ns = Some(ns);
        if kind.ends_with("disconnect") {
            self.disconnects += 1;
            let reason = r["payload"]["reason"].as_str().unwrap_or("").to_owned();
            if self.disconnect_list.len() < LIST {
                self.disconnect_list.push(json!({"wal_sequence": sequence, "connection": connection, "receive_ns": ns, "reason": reason}));
            }
            *self.disconnect_reasons.entry(reason).or_default() += 1;
            self.session_open = false;
            self.book_state = BookState::NeedSnapshot;
            return Ok(());
        }
        if !self.session_open || self.connection != Some(connection) {
            self.sessions += 1;
            self.session_open = true;
            self.connection = Some(connection);
            self.book_state = BookState::NeedSnapshot;
        }
        if kind != "public" {
            return Ok(());
        }
        let parsed;
        let v = match r["raw"].as_str() {
            Some(raw) => match serde_json::from_str::<Value>(raw) {
                Ok(v) => {
                    parsed = v;
                    &parsed
                }
                Err(_) => {
                    *self.by_type.entry("unparsable".into()).or_default() += 1;
                    return Ok(());
                }
            },
            None => &r["payload"],
        };
        let m = classify(self.venue, v);
        *self.by_type.entry(m.kind.clone()).or_default() += 1;
        for c in &m.categories {
            if let Some(cat) = self.categories.get_mut(c) {
                cat.see(ns, sequence);
            }
        }
        if let Some(e) = m.exchange_ms {
            self.exchange_frames += 1;
            self.exchange_range = Some(match self.exchange_range {
                None => (e, e),
                Some((a, b)) => (a.min(e), b.max(e)),
            });
            // 0.1 ms bins of exchange time minus receive time.
            let offset = (e as f64 * 10.0 - ns as f64 / 100_000.0).floor() as i64;
            if let Some(h) = self.offsets.last_mut() {
                h.add(offset, 1);
            }
        }
        if let Some(b) = m.book {
            self.book_message(sequence, connection, b);
        }
        Ok(())
    }

    fn gap(&mut self, sequence: u64, connection: u64, expected: u64, got: u64) {
        self.book.gaps += 1;
        if self.book.gap_list.len() < LIST {
            self.book.gap_list.push(json!({"wal_sequence": sequence, "connection": connection, "expected": expected, "got": got}));
        }
    }

    fn book_message(&mut self, sequence: u64, connection: u64, b: BookMessage) {
        match b {
            BookMessage::Snapshot(s) => {
                self.book.snapshots += 1;
                self.book_state = match self.venue {
                    Venue::Binance => BookState::Kraken(s),
                    Venue::Binance => BookState::Binance {
                        last: s,
                        bridged: false,
                    },
                };
            }
            BookMessage::Kraken(s) => {
                self.book.deltas += 1;
                match self.book_state {
                    BookState::Kraken(previous) => {
                        if previous.checked_add(1) != Some(s) {
                            self.gap(sequence, connection, previous + 1, s);
                        }
                        self.book_state = BookState::Kraken(s);
                    }
                    _ => self.book.before_snapshot += 1,
                }
            }
            BookMessage::Binance {
                first,
                last,
                parent,
            } => {
                self.book.deltas += 1;
                match self.book_state {
                    BookState::Binance {
                        last: known,
                        bridged: false,
                    } => {
                        if last < known {
                            self.book.stale_dropped += 1;
                        } else if first <= known {
                            self.book_state = BookState::Binance {
                                last,
                                bridged: true,
                            };
                        } else {
                            self.book.bridge_failures += 1;
                            self.book_state = BookState::NeedSnapshot;
                        }
                    }
                    BookState::Binance {
                        last: known,
                        bridged: true,
                    } => {
                        if last <= known {
                            self.book.stale_dropped += 1;
                        } else {
                            if parent != known {
                                self.gap(sequence, connection, known, parent);
                            }
                            self.book_state = BookState::Binance {
                                last,
                                bridged: true,
                            };
                        }
                    }
                    _ => self.book.before_snapshot += 1,
                }
            }
        }
    }
}

fn utc(ms: u64) -> String {
    // Civil date from days since 1970-01-01 (proleptic Gregorian).
    let days = (ms / 86_400_000) as i64;
    let rest = ms % 86_400_000;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rest / 3_600_000,
        rest / 60_000 % 60,
        rest / 1_000 % 60,
        rest % 1_000
    )
}

fn tenth(x: Option<i64>) -> Value {
    x.map_or(Value::Null, |x| json!(x as f64 / 10.0))
}

pub fn run(options: &Options) -> Result<Report> {
    let (segments, not_read) = discover(&options.wal)?;
    let mut a = Analysis::new(options.venue, &options.symbol);
    let mut files = Vec::new();
    let mut missing = Vec::new();
    let mut error: Option<String> = None;
    let mut torn = Value::Null;
    let mut head: Option<(u64, [u8; 32])> = None;
    let mut first_sequence = None;
    let mut format: Option<Format> = None;
    let mut previous_index: Option<u64> = None;
    let last_index = segments.last().map_or(0, |s| s.index);
    'files: for s in &segments {
        let mut reader = match FileReader::open(&s.path, options.maximum_record_bytes, format) {
            Ok(r) => r,
            Err(e) => {
                error = Some(format!("{}: {e}", s.path.display()));
                break;
            }
        };
        let header = reader.header();
        if s.index == 0 {
            if !header.first_file {
                error = Some(format!("{}: not segment 0 of a journal", s.path.display()));
                break;
            }
            format = Some(reader.format());
            first_sequence = Some(header.first_sequence);
        } else if header.first_file {
            error = Some(format!("{}: a segment 0 header", s.path.display()));
            break;
        } else if let Some((next, hash)) = head {
            let contiguous = previous_index.is_some_and(|p| p + 1 == s.index);
            if contiguous && (header.first_sequence != next || header.previous_hash != hash) {
                error = Some(format!(
                    "{}: chain failure across segments (header starts at {} after {}, previous hash {})",
                    s.path.display(),
                    header.first_sequence,
                    next,
                    hex(&header.previous_hash)
                ));
                break;
            }
            if !contiguous {
                missing.extend(previous_index.unwrap_or(0) + 1..s.index);
                if header.first_sequence <= next {
                    error = Some(format!(
                        "{}: chain failure across missing segments",
                        s.path.display()
                    ));
                    break;
                }
            }
        }
        let mut records = 0u64;
        for record in reader.by_ref() {
            match record {
                Ok(r) => {
                    records += 1;
                    a.record(r.sequence, &r.payload)?;
                }
                Err(e) => {
                    error = Some(format!("{}: {e}", s.path.display()));
                    files.push(json!({"index": s.index, "path": s.path, "location": s.location, "bytes": reader.bytes(), "first_sequence": header.first_sequence, "records": records}));
                    break 'files;
                }
            }
        }
        if let Some((offset, bytes)) = reader.torn() {
            if s.index != last_index {
                error = Some(format!(
                    "{}: incomplete frame inside a sealed segment",
                    s.path.display()
                ));
                break;
            }
            torn = json!({"path": s.path, "offset": offset, "bytes": bytes});
        }
        files.push(json!({"index": s.index, "path": s.path, "location": s.location, "bytes": reader.bytes(), "first_sequence": header.first_sequence, "records": records}));
        head = Some(reader.head());
        previous_index = Some(s.index);
    }
    Ok(Report(a.finish(
        options,
        files,
        not_read,
        missing,
        json!({
            "verified": error.is_none(),
            "complete": error.is_none() && first_sequence == Some(1),
            "first_sequence": first_sequence,
            "last_sequence": head.map(|h| h.0.saturating_sub(1)),
            "records": 0,
            "torn_tail": torn,
            "error": error,
        }),
    )))
}

impl Analysis {
    fn finish(
        self,
        options: &Options,
        files: Vec<Value>,
        not_read: Vec<PathBuf>,
        missing: Vec<u64>,
        mut chain: Value,
    ) -> Value {
        chain["records"] = json!(self.total);
        if !missing.is_empty() {
            chain["complete"] = json!(false);
        }
        let span_s = match (self.first_ns, self.last_ns) {
            (Some(a), Some(b)) => (b / 1_000_000_000).saturating_sub(a / 1_000_000_000) + 1,
            _ => 0,
        };
        let mut categories = serde_json::Map::new();
        for (name, c) in &self.categories {
            let mut counts: Vec<u64> = c.per_second.values().copied().collect();
            counts.sort_unstable();
            let zeros = span_s.saturating_sub(counts.len() as u64);
            let total = zeros + counts.len() as u64;
            let q = |q: f64| -> u64 {
                if total == 0 {
                    return 0;
                }
                let rank = ((total as f64 * q).ceil() as u64).clamp(1, total);
                if rank <= zeros {
                    0
                } else {
                    counts[(rank - zeros - 1) as usize]
                }
            };
            categories.insert(
                (*name).into(),
                json!({
                    "messages": c.messages,
                    "longest_silence_ms": c.longest_gap_ns as f64 / 1e6,
                    "longest_silence_after_wal_sequence": c.longest_after_sequence,
                    "rate_per_s": {"p50": q(0.5), "p90": q(0.9), "p99": q(0.99), "max": counts.last().copied().unwrap_or(0)},
                }),
            );
        }
        // Latency above each run's floor (its 0.1st percentile latency, i.e.
        // the 99.9th percentile of exchange-minus-receive), merged.
        let mut above = Histogram::default();
        let mut raw = Histogram::default();
        let mut runs = 0;
        for h in &self.offsets {
            let Some(floor) = h.quantile(0.999) else {
                continue;
            };
            runs += 1;
            for (k, n) in &h.0 {
                above.add((floor - k).max(0), *n);
                raw.add(*k, *n);
            }
        }
        let exchange_time = json!({
            "frames": self.exchange_frames,
            "runs": runs,
            "clock": "receive_ns is the service monotonic clock, not wall time",
            "offset_ms": {
                "min": tenth(raw.0.keys().next().copied()),
                "p50": tenth(raw.quantile(0.5)),
                "max": tenth(raw.0.keys().next_back().copied()),
            },
            "latency_above_floor_ms": {
                "p50": tenth(above.quantile(0.5)),
                "p90": tenth(above.quantile(0.9)),
                "p99": tenth(above.quantile(0.99)),
                "p999": tenth(above.quantile(0.999)),
                "max": tenth(above.0.keys().next_back().copied()),
            },
        });
        let mut summary = vec![format!(
            "{} {}: {} records in {} files, chain {}{}",
            options.venue.name(),
            options.symbol,
            self.total,
            files.len(),
            if chain["verified"] == true {
                "verified"
            } else {
                "FAILED"
            },
            if chain["complete"] == true {
                ", complete from record 1"
            } else {
                ", NOT complete (missing or unread segments)"
            }
        )];
        if let Some(e) = chain["error"].as_str() {
            summary.push(format!("chain error: {e}"));
        }
        if let (Some(a), Some(b)) = (self.first_ns, self.last_ns) {
            summary.push(format!(
                "receive span {:.1} s (service clock){}",
                (b - a) as f64 / 1e9,
                self.exchange_range.map_or(String::new(), |(x, y)| format!(
                    "; exchange time {} .. {}",
                    utc(x),
                    utc(y)
                ))
            ));
        }
        summary.push(format!(
            "connections: {} sessions, {} disconnects {:?}",
            self.sessions, self.disconnects, self.disconnect_reasons
        ));
        summary.push(format!(
            "book: {} snapshots, {} deltas, {} sequence gaps, {} before a snapshot, {} bridge failures",
            self.book.snapshots,
            self.book.deltas,
            self.book.gaps,
            self.book.before_snapshot,
            self.book.bridge_failures
        ));
        for (name, c) in &categories {
            summary.push(format!(
                "{name}: {} messages, longest silence {:.1} ms, per-second p50/p99/max {}/{}/{}",
                c["messages"],
                c["longest_silence_ms"].as_f64().unwrap_or(0.0),
                c["rate_per_s"]["p50"],
                c["rate_per_s"]["p99"],
                c["rate_per_s"]["max"]
            ));
        }
        summary.push(format!(
            "exchange-minus-receive on {} frames: latency above floor p50/p99/max {}/{}/{} ms",
            self.exchange_frames,
            exchange_time["latency_above_floor_ms"]["p50"],
            exchange_time["latency_above_floor_ms"]["p99"],
            exchange_time["latency_above_floor_ms"]["max"]
        ));
        summary.push(format!(
            "receive clock {}: {} decreases, {} repeats; faults {}; stops {:?}",
            if self.decreases == 0 {
                "monotonic"
            } else {
                "NOT monotonic"
            },
            self.decreases,
            self.equal,
            self.faults,
            self.stops
                .iter()
                .map(|s| if s["clean"] == true {
                    "clean"
                } else {
                    "unclean"
                })
                .collect::<Vec<_>>()
        ));
        if !missing.is_empty() || !not_read.is_empty() {
            summary.push(format!(
                "missing segments {missing:?}; not read (compressed/renamed/duplicate): {}",
                not_read.len()
            ));
        }
        json!({
            "wal": options.wal,
            "venue": options.venue.name(),
            "symbol": options.symbol,
            "files": files,
            "not_read": not_read,
            "missing_segments": missing,
            "chain": chain,
            "records": {
                "total": self.total,
                "by_variant": self.by_variant,
                "by_source": self.by_source,
                "by_type": self.by_type,
            },
            "time": {
                "first_receive_ns": self.first_ns,
                "last_receive_ns": self.last_ns,
                "receive_span_s": self.first_ns.zip(self.last_ns).map(|(a, b)| (b - a) as f64 / 1e9),
                "first_exchange_ms": self.exchange_range.map(|r| r.0),
                "last_exchange_ms": self.exchange_range.map(|r| r.1),
                "first_exchange_utc": self.exchange_range.map(|r| utc(r.0)),
                "last_exchange_utc": self.exchange_range.map(|r| utc(r.1)),
            },
            "receive_clock": {
                "monotonic": self.decreases == 0,
                "decreases": self.decreases,
                "equal": self.equal,
                "first_decreases": self.first_decreases,
            },
            "connections": {
                "sessions": self.sessions,
                "disconnects": self.disconnects,
                "disconnect_reasons": self.disconnect_reasons,
                "disconnect_list": self.disconnect_list,
            },
            "book": {
                "snapshots": self.book.snapshots,
                "deltas": self.book.deltas,
                "gaps": self.book.gaps,
                "gap_list": self.book.gap_list,
                "deltas_before_snapshot": self.book.before_snapshot,
                "stale_dropped": self.book.stale_dropped,
                "bridge_failures": self.book.bridge_failures,
            },
            "exchange_time": exchange_time,
            "categories": categories,
            "faults": {
                "count": self.faults,
                "by_reason": self.fault_reasons,
                "list": self.fault_list,
            },
            "stops": self.stops,
            "summary": summary,
        })
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn utc_dates() {
        assert_eq!(super::utc(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(super::utc(951_782_400_000), "2000-02-29T00:00:00.000Z");
        assert_eq!(super::utc(1_794_446_380_454), "2026-11-12T01:19:40.454Z");
    }

    #[test]
    fn segment_names() {
        assert_eq!(
            super::segment_index("e.wal.seg000003", "e.wal"),
            Some((3, true))
        );
        assert_eq!(
            super::segment_index("e.wal.seg000003.gz", "e.wal"),
            Some((3, false))
        );
        assert_eq!(super::segment_index("e.wal.seg03", "e.wal"), None);
        assert_eq!(super::segment_index("core.wal.seg000003", "e.wal"), None);
    }
}
