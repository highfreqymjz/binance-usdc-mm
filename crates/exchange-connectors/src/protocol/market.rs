//! Public frames: one pass from the wire bytes to the event's typed
//! structure, on the stream worker. Field precision is independent of
//! order-entry filters.
//!
//! Each public event has its own structure with the fields the venue
//! documents and the kernel consumes: decimals are borrowed from the frame
//! and go straight to atoms, sequences are `u64`, depth sides decode directly
//! into their final integer levels. A field the structure does not name is
//! ignored; a missing or mistyped field refuses the frame. What depends on the book or on the ingress epoch (snapshot bridge,
//! parent sequence, duplicates) is decided by `market::MarketAdapter` on the
//! event thread, from the typed frame alone.
use crate::{Result, wide_atoms};
use mm_core::{
    Units,
    facts::{FundingForecast, Level, OfficialMark, PublicTrade, Ticker},
    input::{Fact, PublicStream},
    joint::controller::Identity,
};
use serde::de::{self, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, Visitor};
use serde::Deserialize;
use serde::de::Error as _;
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};
use std::{cell::Cell, fmt, marker::PhantomData};

/// A venue decimal at its own precision: `atoms / 10^scale`.
struct Exact {
    atoms: i128,
    scale: u8,
}
impl Exact {
    fn parse(raw: &str) -> Result<Self> {
        let mut parts = raw.split(['e', 'E']);
        let mantissa = parts.next().ok_or("missing decimal")?;
        let exponent: i32 = parts
            .next()
            .map_or(Ok(0), |e| e.parse().map_err(|_| "invalid decimal exponent"))?;
        if parts.next().is_some() {
            return Err("invalid decimal exponent".into());
        }
        let fraction = mantissa.split_once('.').map_or(0, |(_, f)| f.len());
        let required =
            i64::try_from(fraction).map_err(|_| "decimal scale overflow")? - i64::from(exponent);
        let scale = u8::try_from(required.max(0)).map_err(|_| "decimal scale overflow")?;
        if scale > 18 {
            return Err("decimal field exceeds supported precision".into());
        }
        let mut value = Self {
            atoms: wide_atoms(raw, scale)?,
            scale,
        };
        while value.scale > 0 && value.atoms % 10 == 0 {
            value.atoms /= 10;
            value.scale -= 1;
        }
        Ok(value)
    }
}

/// One of `keys`, or `None` for a key the structure does not name.
struct Key<'k>(&'k [&'static str]);
impl<'de> DeserializeSeed<'de> for Key<'_> {
    type Value = Option<&'static str>;
    fn deserialize<D: Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> std::result::Result<Self::Value, D::Error> {
        deserializer.deserialize_str(self)
    }
}
impl Visitor<'_> for Key<'_> {
    type Value = Option<&'static str>;
    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("an object key")
    }
    fn visit_str<E: de::Error>(self, key: &str) -> std::result::Result<Self::Value, E> {
        Ok(self.0.iter().copied().find(|known| *known == key))
    }
}
/// The value of `key`; a value of another type is refused by that name.
fn field<'de, A: MapAccess<'de>, T: Deserialize<'de>>(
    map: &mut A,
    key: &str,
) -> std::result::Result<T, A::Error> {
    map.next_value()
        .map_err(|e| de::Error::custom(format_args!("field `{key}`: {e}")))
}
// Carry the instrument scale into serde without a thread-local binding or
// an intermediate vector of borrowed strings.
struct SideSeed<'a> {
    units: &'a Units,
    key: &'static str,
    snapshot: bool,
}

impl<'de> DeserializeSeed<'de> for SideSeed<'_> {
    type Value = Vec<Level>;
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> std::result::Result<Self::Value, D::Error> {
        d.deserialize_seq(self)
    }
}

impl<'de> Visitor<'de> for SideSeed<'_> {
    type Value = Vec<Level>;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("an array of price/quantity pairs")
    }
    fn visit_seq<A: de::SeqAccess<'de>>(self, mut rows: A) -> std::result::Result<Vec<Level>, A::Error> {
        // The core owns Vec<Level>. Stage small deltas inline so conversion
        // allocates exactly once; spilled sides transfer their allocation.
        let mut levels = smallvec::SmallVec::<[Level; 32]>::new();
        let invalid = |e: String| A::Error::custom(format_args!("field `{}`: {e}", self.key));
        while let Some((price, quantity)) = rows.next_element::<(&'de str, &'de str)>()? {
            if self.snapshot && levels.len() == REST_DEPTH_LEVELS {
                return Err(A::Error::custom("snapshot exceeds requested depth"));
            }
            if self.snapshot && levels.is_empty() {
                levels.reserve_exact(REST_DEPTH_LEVELS);
            }
            levels.push(Level {
                price: atoms(price, self.units.price_decimals).map_err(invalid)?,
                quantity: atoms(quantity, self.units.quantity_decimals).map_err(invalid)?,
            });
        }
        // Charge actual capacity at ingress instead of reallocating to shrink.
        Ok(levels.into_vec())
    }
}

struct DepthSeed<'a> {
    scope: &'a Scope,
    snapshot: bool,
}

impl<'de> DeserializeSeed<'de> for DepthSeed<'_> {
    type Value = Event;
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> std::result::Result<Event, D::Error> {
        d.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for DepthSeed<'_> {
    type Value = Event;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a Binance depth object")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<Event, A::Error> {
        let (mut event, mut symbol, mut first, mut last, mut parent) = (None, None, None, None, None);
        let (mut event_ms, mut transaction_ms, mut bids, mut asks) = (None, None, None, None);
        let keys: &[&'static str] = if self.snapshot {
            &["lastUpdateId", "E", "T", "bids", "asks"]
        } else {
            &["e", "E", "T", "s", "U", "u", "pu", "b", "a"]
        };
        while let Some(name) = map.next_key_seed(Key(keys))? {
            let Some(key) = name else {
                map.next_value::<IgnoredAny>()?;
                continue;
            };
            macro_rules! read {
                ($slot:ident, $value:expr) => {{
                    if $slot.is_some() { return Err(A::Error::duplicate_field(key)); }
                    $slot = Some($value);
                }};
            }
            let side = SideSeed { units: &self.scope.units, key, snapshot: self.snapshot };
            match key {
                "e" => read!(event, field::<_, &'de str>(&mut map, key)?),
                "s" => read!(symbol, field::<_, &'de str>(&mut map, key)?),
                "U" => read!(first, field(&mut map, key)?),
                "u" | "lastUpdateId" => read!(last, field(&mut map, key)?),
                "pu" => read!(parent, field(&mut map, key)?),
                "E" => read!(event_ms, field::<_, Option<u64>>(&mut map, key)?),
                "T" => read!(transaction_ms, field::<_, Option<u64>>(&mut map, key)?),
                "b" | "bids" => read!(bids, map.next_value_seed(side)?),
                "a" | "asks" => read!(asks, map.next_value_seed(side)?),
                _ => return Err(A::Error::custom("unknown depth key")),
            }
        }
        let missing = |key: &'static str| A::Error::missing_field(key);
        let event_ms = event_ms.flatten();
        let transaction_ms = transaction_ms.flatten();
        let (stream, native_sequence, content) = if self.snapshot {
            (PublicStream::DepthSnapshot, last.ok_or_else(|| missing("lastUpdateId"))?,
             Content::Snapshot {
                 bids: bids.ok_or_else(|| missing("bids"))?,
                 asks: asks.ok_or_else(|| missing("asks"))?,
             })
        } else {
            if event.ok_or_else(|| missing("e"))? != "depthUpdate" {
                return Err(A::Error::custom("field `e`: not a depth update"));
            }
            if symbol.ok_or_else(|| missing("s"))? != self.scope.instrument.as_str() {
                return Err(A::Error::custom("foreign Binance product"));
            }
            event_ms.ok_or_else(|| missing("E"))?;
            transaction_ms.ok_or_else(|| missing("T"))?;
            let first = first.ok_or_else(|| missing("U"))?;
            let last = last.ok_or_else(|| missing("u"))?;
            if first > last { return Err(A::Error::custom("fields `U`, `u`: invalid depth event")); }
            (PublicStream::DepthDelta, last, Content::Depth {
                first, parent: parent.ok_or_else(|| missing("pu"))?,
                bids: bids.ok_or_else(|| missing("b"))?,
                asks: asks.ok_or_else(|| missing("a"))?,
            })
        };
        Ok(Event { source: Source { stream, native_sequence, event_ms, transaction_ms }, content })
    }
}

/// `<symbol>@bookTicker`: the best bid and ask.
#[derive(Deserialize)]
struct BookTicker<'a> {
    #[serde(rename = "e")]
    event: &'a str,
    #[serde(rename = "u")]
    update_id: u64,
    #[serde(rename = "s")]
    symbol: &'a str,
    #[serde(rename = "b")]
    bid: &'a str,
    #[serde(rename = "B")]
    bid_quantity: &'a str,
    #[serde(rename = "a")]
    ask: &'a str,
    #[serde(rename = "A")]
    ask_quantity: &'a str,
    #[serde(rename = "T")]
    transaction_ms: u64,
    #[serde(rename = "E")]
    event_ms: u64,
}
/// `<symbol>@aggTrade`. `nq` is the quantity excluding RPI orders.
#[derive(Deserialize)]
struct AggTrade<'a> {
    #[serde(rename = "e")]
    event: &'a str,
    #[serde(rename = "E")]
    event_ms: u64,
    #[serde(rename = "a")]
    id: u64,
    #[serde(rename = "s")]
    symbol: &'a str,
    #[serde(rename = "p")]
    price: &'a str,
    #[serde(rename = "q")]
    quantity: &'a str,
    #[serde(borrow, default, rename = "nq")]
    normal_quantity: Option<&'a str>,
    #[serde(rename = "f")]
    first_trade_id: u64,
    #[serde(rename = "l")]
    last_trade_id: u64,
    #[serde(rename = "T")]
    transaction_ms: u64,
    #[serde(rename = "m")]
    buyer_is_maker: bool,
}
/// `<symbol>@markPrice@1s`. `T` is the next funding time, not a
/// transaction time.
#[derive(Deserialize)]
struct MarkPrice<'a> {
    #[serde(rename = "e")]
    event: &'a str,
    #[serde(rename = "E")]
    event_ms: u64,
    #[serde(rename = "s")]
    symbol: &'a str,
    #[serde(rename = "p")]
    price: &'a str,
    #[serde(rename = "i")]
    index: &'a str,
    #[serde(rename = "r")]
    funding_rate: &'a str,
    #[serde(rename = "T")]
    next_funding_ms: u64,
}
/// The stream a combined-stream frame names (`<symbol>@<stream>...`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    BookTicker,
    Depth,
    AggTrade,
    MarkPrice,
}
enum Wire<'a> {
    Ticker(BookTicker<'a>),
    Depth(Event),
    Trade(AggTrade<'a>),
    Mark(MarkPrice<'a>),
}
/// `{"stream": name, "data": event}`: the stream name selects the event's
/// structure. With the name first, as the venue sends it, the event is read
/// straight into that structure; an event that precedes its name is kept as
/// its text and read once the name is known.
struct Combined<'k, 'a> {
    /// The named stream, kept for the caller when the event is refused.
    kind: &'k Cell<Option<Kind>>,
    scope: &'k Scope,
    lifetime: PhantomData<&'a ()>,
}
impl<'de: 'a, 'a> Visitor<'de> for Combined<'_, 'a> {
    type Value = Wire<'a>;
    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a combined stream frame")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<Wire<'a>, A::Error> {
        let mut wire = None;
        let mut unread: Option<&'de RawValue> = None;
        while let Some(key) = map.next_key_seed(Key(&["stream", "data"]))? {
            match key {
                Some("stream") => {
                    if self.kind.get().is_some() {
                        self.kind.set(None);
                        return Err(de::Error::duplicate_field("stream"));
                    }
                    let name: &str = field(&mut map, "stream")?;
                    let suffix = name.split_once('@')
                        .filter(|(symbol, _)| symbol.eq_ignore_ascii_case(&self.scope.instrument))
                        .map(|(_, suffix)| suffix);
                    self.kind.set(Some(match suffix {
                        Some("bookTicker") => Kind::BookTicker,
                        Some("depth@100ms") => Kind::Depth,
                        Some("aggTrade") => Kind::AggTrade,
                        Some("markPrice@1s") => Kind::MarkPrice,
                        _ => return Err(de::Error::custom("unexpected public stream")),
                    }));
                }
                Some("data") if wire.is_some() || unread.is_some() => {
                    return Err(de::Error::duplicate_field("data"));
                }
                Some("data") => match self.kind.get() {
                    Some(Kind::BookTicker) => wire = Some(Wire::Ticker(field(&mut map, "data")?)),
                    Some(Kind::Depth) => wire = Some(Wire::Depth(map.next_value_seed(DepthSeed { scope: self.scope, snapshot: false })?)),
                    Some(Kind::AggTrade) => wire = Some(Wire::Trade(field(&mut map, "data")?)),
                    Some(Kind::MarkPrice) => wire = Some(Wire::Mark(field(&mut map, "data")?)),
                    None => unread = Some(map.next_value()?),
                },
                _ => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        if self.kind.get().is_none() {
            return Err(de::Error::custom("field `stream` is missing"));
        }
        if let Some(unread) = unread {
            fn event<'de, T: Deserialize<'de>, E: de::Error>(
                unread: &'de RawValue,
            ) -> std::result::Result<T, E> {
                serde_json::from_str(unread.get())
                    .map_err(|e| de::Error::custom(format_args!("field `data`: {e}")))
            }
            wire = Some(match self.kind.get() {
                Some(Kind::BookTicker) => Wire::Ticker(event(unread)?),
                Some(Kind::Depth) => Wire::Depth(DepthSeed { scope: self.scope, snapshot: false }
                    .deserialize(&mut serde_json::Deserializer::from_str(unread.get()))
                    .map_err(A::Error::custom)?),
                Some(Kind::AggTrade) => Wire::Trade(event(unread)?),
                Some(Kind::MarkPrice) => Wire::Mark(event(unread)?),
                None => return Err(de::Error::custom("field `stream`: not a subscribed stream")),
            });
        }
        wire.ok_or_else(|| de::Error::custom("field `data` is missing"))
    }
}

/// Why a public frame was refused. Only `Book` invalidates the order book;
/// `Frame` is a malformed non-book message that is reported and dropped.
#[derive(Debug, Clone)]
pub enum Reject {
    Book(String),
    Frame(String),
}
/// Which stream an event belongs to and its identity there.
#[derive(Debug, Clone)]
pub struct Source {
    pub stream: PublicStream,
    /// The event's own sequence: `u` of a depth update, `lastUpdateId` of
    /// a snapshot, the trade, ticker or mark identity otherwise.
    pub native_sequence: u64,
    pub event_ms: Option<u64>,
    pub transaction_ms: Option<u64>,
}
/// What an event says, in the kernel's units.
#[derive(Debug, Clone)]
pub enum Content {
    Snapshot {
        bids: Vec<Level>,
        asks: Vec<Level>,
    },
    Depth {
        /// `U`: the first update the event covers.
        first: u64,
        /// `pu`: the last update of the previous event.
        parent: u64,
        bids: Vec<Level>,
        asks: Vec<Level>,
    },
    Trade(PublicTrade),
    Ticker(Ticker),
    /// The facts of a mark price update.
    Facts(Vec<Fact>),
}
#[derive(Debug, Clone)]
pub struct Event {
    pub source: Source,
    pub content: Content,
}
/// One public frame, decoded once, off the event thread.
#[derive(Debug, Clone)]
pub struct PublicFrame {
    /// Of a decoded event: SHA-256 of its stream, native identity, venue
    /// times and converted content (`identity`), so the same exchange event
    /// has the same identity on any connection and in any wrapper, and
    /// differs only when a field the kernel consumes differs. Of a refused
    /// frame: SHA-256 of its bytes.
    pub evidence_sha256: String,
    pub event: std::result::Result<Event, Reject>,
}
/// Feeds the fields of one event to its identity hash, each at a fixed
/// width in a fixed order.
// Two SHA-256 blocks cover each ordinary ticker, trade or mark.
// Depth sides stream through the same staging area regardless of size.
#[derive(Default)]
struct Hasher {
    digest: Sha256,
    pending: smallvec::SmallVec<[u8; 128]>,
}

impl Hasher {
    fn append<const N: usize>(&mut self, bytes: [u8; N]) {
        if self.pending.len() + N > self.pending.capacity() {
            self.digest.update(&self.pending);
            self.pending.clear();
        }
        self.pending.extend_from_slice(&bytes);
    }

    fn u64(&mut self, value: u64) { self.append(value.to_le_bytes()); }
    fn i64(&mut self, value: i64) { self.append(value.to_le_bytes()); }
    fn i128(&mut self, value: i128) { self.append(value.to_le_bytes()); }

    fn option(&mut self, value: Option<u64>) {
        self.append([u8::from(value.is_some())]);
        self.u64(value.unwrap_or(0));
    }

    fn levels(&mut self, levels: &[Level]) {
        self.u64(levels.len() as u64);
        for level in levels {
            self.i64(level.price);
            self.i64(level.quantity);
        }
    }

    fn finish(mut self) -> [u8; 32] {
        self.digest.update(&self.pending);
        self.digest.finalize().into()
    }
}

fn identity(event: &Event) -> String {
    let mut hash = Hasher::default();
    let source = &event.source;
    hash.append([match source.stream {
        PublicStream::DepthSnapshot => 1u8,
        PublicStream::DepthDelta => 2,
        PublicStream::AggregateTrade => 3,
        PublicStream::BookTicker => 4,
        PublicStream::Mark => 6,
    }]);
    hash.u64(source.native_sequence);
    hash.option(source.event_ms);
    hash.option(source.transaction_ms);
    match &event.content {
        Content::Snapshot { bids, asks } => {
            hash.levels(bids);
            hash.levels(asks);
        }
        Content::Depth {
            first,
            parent,
            bids,
            asks,
        } => {
            hash.u64(*first);
            hash.u64(*parent);
            hash.levels(bids);
            hash.levels(asks);
        }
        Content::Trade(trade) => {
            hash.i64(trade.side.into());
            hash.i64(trade.price);
            hash.i64(trade.quantity);
            hash.append([u8::from(trade.normal_quantity.is_some())]);
            hash.i64(trade.normal_quantity.unwrap_or(0));
            let (first, last) = trade.trade_ids.unwrap_or((0, 0));
            hash.u64(first);
            hash.u64(last);
        }
        Content::Ticker(ticker) => {
            hash.i64(ticker.bid);
            hash.i64(ticker.bid_quantity);
            hash.i64(ticker.ask);
            hash.i64(ticker.ask_quantity);
        }
        Content::Facts(facts) => {
            for fact in facts {
                match fact {
                    Fact::OfficialMark(mark) | Fact::ReferencePrice(mark) => {
                        hash.i64(mark.price_atoms);
                        let residual = mark.residual.map_or((0, 0), |r| (r.numerator, r.scale));
                        hash.i64(residual.0);
                        hash.u64(residual.1.into());
                    }
                    Fact::FundingForecast(forecast) => {
                        hash.i128(forecast.rate_atoms);
                        hash.u64(forecast.rate_scale.into());
                        hash.u64(forecast.next_funding_ms);
                    }
                    _ => {}
                }
            }
        }
    }
    crate::digest_hex(&hash.finish())
}
// Binance normally publishes unsigned prices and sizes at exactly the
// instrument scale. Up to 18 digits fit in i64 without overflow checks.
// Other representations retain the kernel's exact parser and diagnostics.
#[inline]
fn atoms(text: &str, decimals: u8) -> Result<i64> {
    let bytes = text.as_bytes();
    let scale = usize::from(decimals);
    if scale > 0 && bytes.len() <= 19 && bytes.len() > scale + 1 {
        let dot = bytes.len() - scale - 1;
        if bytes[dot] == b'.' {
            let mut n = 0i64;
            for &b in bytes[..dot].iter().chain(&bytes[dot + 1..]) {
                if !b.is_ascii_digit() {
                    return mm_core::atoms(text, decimals);
                }
                n = n * 10 + i64::from(b - b'0');
            }
            return Ok(n);
        }
    }
    mm_core::atoms(text, decimals)
}

fn amount(key: &str, text: &str, decimals: u8) -> std::result::Result<i64, Reject> {
    atoms(text, decimals).map_err(|e| Reject::Frame(format!("field `{key}`: {e}")))
}

#[test]
fn depth_batches_preserve_every_level_and_identity_bytes() {
    let units = Units { price_decimals: 0, quantity_decimals: 0, tick: 1, lot: 1 };
    let side = || SideSeed { units: &units, key: "b", snapshot: false };
    for n in [0, 1, 3, 4, 5, 31, 32, 33, 1000] {
        let pairs: Vec<_> = (0..n).map(|i| [i.to_string(), (i + 1).to_string()]).collect();
        let json = serde_json::to_string(&pairs).unwrap();
        let levels = side().deserialize(&mut serde_json::Deserializer::from_str(&json)).unwrap();
        assert_eq!(levels.len(), n);
        let mut expected = Sha256::new();
        expected.update((n as u64).to_le_bytes());
        for (i, level) in levels.iter().enumerate() {
            assert_eq!((level.price, level.quantity), (i as i64, i as i64 + 1));
            expected.update(level.price.to_le_bytes());
            expected.update(level.quantity.to_le_bytes());
        }
        let mut actual = Hasher::default();
        actual.levels(&levels);
        assert_eq!(actual.finish(), <[u8; 32]>::from(expected.finalize()));
    }
    for invalid in [r#"[["1"]]"#, r#"[["1","2","3"]]"#, r#"[["1",2]]"#] {
        assert!(side().deserialize(&mut serde_json::Deserializer::from_str(invalid)).is_err());
    }
}

#[test]
fn wire_decimal_matches_exact_parser() {
    for scale in 0..=19 {
        for text in ["0.00", "12.34", "1.0000", "0.1", "001.020", "-1.25", "1e-2",
                     "99999999999999999.9", "92233720368547758.08", "1.", ".5", "1.2.3",
                     "é.12", "1.é", "1.2x", "", "00", "1.000000000000000000"] {
            assert_eq!(atoms(text, scale), mm_core::atoms(text, scale), "{text} at {scale}");
        }
    }
}

/// The contract a public session decodes for.
#[derive(Debug, Clone)]
pub struct Scope {
    instrument: String,
    units: Units,
}
impl Scope {
    pub fn new(identity: &Identity, units: Units) -> Self {
        Self {
            instrument: identity.instrument.clone(),
            units,
        }
    }
    /// The typed frame of one combined-stream frame. `Err`: not JSON.
    pub fn frame(&self, raw: &str, receive_ns: u64) -> Result<PublicFrame> {
        let kind = Cell::new(None);
        let mut deserializer = serde_json::Deserializer::from_str(raw);
        let wire = deserializer
            .deserialize_map(Combined {
                kind: &kind,
                scope: self,
                lifetime: PhantomData,
            })
            .and_then(|wire| deserializer.end().map(|()| wire));
        let event = match wire {
            Ok(Wire::Ticker(ticker)) => self.ticker(&ticker, receive_ns),
            Ok(Wire::Depth(depth)) => Ok(depth),
            Ok(Wire::Trade(trade)) => self.trade(&trade, receive_ns),
            Ok(Wire::Mark(mark)) => self.mark(&mark, receive_ns),
            // JSON, but not the documented event. A depth event that cannot
            // be read leaves the book unknown.
            // An ambiguous envelope cannot rule out a lost depth delta.
            Err(e) if e.is_data() && matches!(kind.get(), None | Some(Kind::Depth)) => {
                Err(Reject::Book(e.to_string()))
            }
            Err(e) if e.is_data() => Err(Reject::Frame(e.to_string())),
            Err(_) => return Err("invalid websocket JSON".into()),
        };
        Ok(Self::finish(raw.as_bytes(), event))
    }
    /// The typed frame of a REST depth snapshot. `Err`: not JSON.
    pub fn snapshot(&self, raw: &[u8]) -> Result<PublicFrame> {
        let mut d = serde_json::Deserializer::from_slice(raw);
        let parsed = DepthSeed { scope: self, snapshot: true }.deserialize(&mut d)
            .and_then(|event| d.end().map(|()| event));
        let event = match parsed {
            Ok(event) => Ok(event),
            Err(e) if e.is_data() => Err(Reject::Book(e.to_string())),
            Err(_) => return Err("invalid snapshot".into()),
        };
        Ok(Self::finish(raw, event))
    }
    fn finish(raw: &[u8], event: std::result::Result<Event, Reject>) -> PublicFrame {
        PublicFrame {
            evidence_sha256: match &event {
                Ok(event) => identity(event),
                Err(_) => crate::hash(raw),
            },
            event,
        }
    }
    fn trade(&self, trade: &AggTrade<'_>, receive_ns: u64) -> std::result::Result<Event, Reject> {
        if trade.event != "aggTrade" {
            return Err(Reject::Frame("field `e`: not an aggregate trade".into()));
        }
        // A foreign symbol invalidates the book: the connection is suspect.
        if trade.symbol != self.instrument {
            return Err(Reject::Book("foreign Binance aggregate trade".into()));
        }
        let price = amount("p", trade.price, self.units.price_decimals)?;
        let quantity = amount("q", trade.quantity, self.units.quantity_decimals)?;
        let normal_quantity = trade
            .normal_quantity
            .map(|text| amount("nq", text, self.units.quantity_decimals))
            .transpose()?;
        if price <= 0
            || quantity <= 0
            || trade.first_trade_id > trade.last_trade_id
            || normal_quantity.is_some_and(|normal| normal < 0 || normal > quantity)
        {
            return Err(Reject::Frame("invalid aggregate trade".into()));
        }
        Ok(Event {
            source: Source {
                stream: PublicStream::AggregateTrade,
                native_sequence: trade.id,
                event_ms: Some(trade.event_ms),
                transaction_ms: Some(trade.transaction_ms),
            },
            content: Content::Trade(PublicTrade {
                trade_id: trade.id,
                side: if trade.buyer_is_maker { -1 } else { 1 },
                price,
                quantity,
                normal_quantity,
                receive_ns,
                trade_ids: Some((trade.first_trade_id, trade.last_trade_id)),
            }),
        })
    }
    fn mark(&self, mark: &MarkPrice<'_>, receive_ns: u64) -> std::result::Result<Event, Reject> {
        if mark.event != "markPriceUpdate" {
            return Err(Reject::Frame("field `e`: not a mark price update".into()));
        }
        if mark.symbol != self.instrument {
            return Err(Reject::Book("foreign Binance mark price".into()));
        }
        // Mark and index prices are published with more digits than the
        // price grid; they are never order prices. The Mark keeps the
        // venue's digits for valuation. The index is read only for its
        // presence and freshness, so it keeps the atom alone.
        let decimals = self.units.price_decimals;
        let exact = |key: &str, text: &str| {
            Exact::parse(text).map_err(|e| Reject::Frame(format!("field `{key}`: {e}")))
        };
        let venue = |key: &str, text: &str| {
            let price = exact(key, text)?;
            OfficialMark::from_venue(price.atoms, price.scale, decimals, receive_ns)
                .map_err(|e| Reject::Frame(format!("field `{key}`: {e}")))
        };
        let rate = exact("r", mark.funding_rate)?;
        Ok(Event {
            source: Source {
                stream: PublicStream::Mark,
                native_sequence: mark.event_ms,
                event_ms: Some(mark.event_ms),
                transaction_ms: None,
            },
            content: Content::Facts(vec![
                Fact::OfficialMark(venue("p", mark.price)?),
                Fact::ReferencePrice(OfficialMark {
                    residual: None,
                    ..venue("i", mark.index)?
                }),
                Fact::FundingForecast(FundingForecast {
                    rate_atoms: rate.atoms,
                    rate_scale: rate.scale,
                    next_funding_ms: mark.next_funding_ms,
                    event_ms: mark.event_ms,
                    receive_ns,
                }),
            ]),
        })
    }
    fn ticker(&self, ticker: &BookTicker<'_>, receive_ns: u64) -> std::result::Result<Event, Reject> {
        if ticker.event != "bookTicker" {
            return Err(Reject::Frame("field `e`: not a book ticker".into()));
        }
        if ticker.symbol != self.instrument {
            return Err(Reject::Book("foreign Binance book ticker".into()));
        }
        let units = &self.units;
        let touch = Ticker {
            bid: amount("b", ticker.bid, units.price_decimals)?,
            bid_quantity: amount("B", ticker.bid_quantity, units.quantity_decimals)?,
            ask: amount("a", ticker.ask, units.price_decimals)?,
            ask_quantity: amount("A", ticker.ask_quantity, units.quantity_decimals)?,
            receive_ns,
        };
        Ok(Event {
            source: Source {
                stream: PublicStream::BookTicker,
                native_sequence: ticker.update_id,
                event_ms: Some(ticker.event_ms),
                transaction_ms: Some(ticker.transaction_ms),
            },
            content: Content::Ticker(touch),
        })
    }
}

pub(crate) const REST_DEPTH_LEVELS: usize = 1_000;
