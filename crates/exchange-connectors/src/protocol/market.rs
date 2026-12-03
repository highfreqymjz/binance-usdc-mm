//! Public frames: one pass from the wire bytes to the event's typed
//! structure, on the stream worker. Field precision is independent of
//! order-entry filters.
//!
//! Each public event has its own structure with the fields the venue
//! documents and the kernel consumes: decimals are borrowed from the frame
//! and go straight to atoms, sequences are `u64`, levels are borrowed
//! `(price, quantity)` pairs. A field the structure does not name is
//! ignored; a missing or mistyped field refuses the frame and names the
//! field. What depends on the book or on the ingress epoch (snapshot bridge,
//! parent sequence, duplicates) is decided by `market::MarketAdapter` on the
//! event thread, from the typed frame alone.
use crate::{Result, wide_atoms};
use mm_core::{
    Units, atoms,
    facts::{FundingForecast, Level, OfficialMark, PublicTrade, Ticker},
    input::{Fact, PublicStream},
    joint::controller::Identity,
};
use serde::de::{self, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, Visitor};
use serde::Deserialize;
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
/// A wire structure read from a JSON object by its documented keys. The
/// first list is required, the second may be absent.
macro_rules! wire_event {
    (
        $(#[$meta:meta])*
        $name:ident {
            $( $key:literal => $field:ident : $ty:ty, )*
        }
        optional {
            $( $okey:literal => $ofield:ident : $oty:ty, )*
        }
    ) => {
        $(#[$meta])*
        struct $name<'a> {
            $( $field: $ty, )*
            $( $ofield: Option<$oty>, )*
        }
        impl<'de: 'a, 'a> Deserialize<'de> for $name<'a> {
            fn deserialize<D: Deserializer<'de>>(
                deserializer: D,
            ) -> std::result::Result<Self, D::Error> {
                struct Fields<'a>(PhantomData<&'a ()>);
                impl<'de: 'a, 'a> Visitor<'de> for Fields<'a> {
                    type Value = $name<'a>;
                    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                        formatter.write_str(concat!("a ", stringify!($name), " object"))
                    }
                    fn visit_map<A: MapAccess<'de>>(
                        self,
                        mut map: A,
                    ) -> std::result::Result<$name<'a>, A::Error> {
                        $( let mut $field: Option<$ty> = None; )*
                        $( let mut $ofield: Option<$oty> = None; )*
                        while let Some(key) =
                            map.next_key_seed(Key(&[$( $key, )* $( $okey, )*]))?
                        {
                            match key {
                                $( Some($key) => $field = Some(field(&mut map, $key)?), )*
                                $( Some($okey) => $ofield = Some(field(&mut map, $okey)?), )*
                                _ => {
                                    map.next_value::<IgnoredAny>()?;
                                }
                            }
                        }
                        Ok($name {
                            $( $field: $field.ok_or_else(|| {
                                de::Error::custom(concat!("field `", $key, "` is missing"))
                            })?, )*
                            $( $ofield, )*
                        })
                    }
                }
                deserializer.deserialize_map(Fields(PhantomData))
            }
        }
    };
}
type Levels<'a> = Vec<(&'a str, &'a str)>;
wire_event! {
    /// `<symbol>@bookTicker`: the best bid and ask.
    BookTicker {
        "e" => event: &'a str,
        "u" => update_id: u64,
        "s" => symbol: &'a str,
        "b" => bid: &'a str,
        "B" => bid_quantity: &'a str,
        "a" => ask: &'a str,
        "A" => ask_quantity: &'a str,
        "T" => transaction_ms: u64,
        "E" => event_ms: u64,
    }
    optional {}
}
wire_event! {
    /// `<symbol>@depth@100ms`: absolute quantities of the changed levels.
    DepthUpdate {
        "e" => event: &'a str,
        "E" => event_ms: u64,
        "T" => transaction_ms: u64,
        "s" => symbol: &'a str,
        "U" => first: u64,
        "u" => last: u64,
        "pu" => parent: u64,
        "b" => bids: Levels<'a>,
        "a" => asks: Levels<'a>,
    }
    optional {}
}
wire_event! {
    /// `<symbol>@aggTrade`. `nq` is the quantity excluding RPI orders.
    AggTrade {
        "e" => event: &'a str,
        "E" => event_ms: u64,
        "a" => id: u64,
        "s" => symbol: &'a str,
        "p" => price: &'a str,
        "q" => quantity: &'a str,
        "f" => first_trade_id: u64,
        "l" => last_trade_id: u64,
        "T" => transaction_ms: u64,
        "m" => buyer_is_maker: bool,
    }
    optional {
        "nq" => normal_quantity: &'a str,
    }
}
wire_event! {
    /// `<symbol>@markPrice@1s`. `T` is the next funding time, not a
    /// transaction time.
    MarkPrice {
        "e" => event: &'a str,
        "E" => event_ms: u64,
        "s" => symbol: &'a str,
        "p" => price: &'a str,
        "i" => index: &'a str,
        "r" => funding_rate: &'a str,
        "T" => next_funding_ms: u64,
    }
    optional {}
}
wire_event! {
    /// `GET /fapi/v1/depth`.
    DepthSnapshot {
        "lastUpdateId" => last_update_id: u64,
        "bids" => bids: Levels<'a>,
        "asks" => asks: Levels<'a>,
    }
    optional {
        "E" => event_ms: u64,
        "T" => transaction_ms: u64,
    }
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
    Depth(DepthUpdate<'a>),
    Trade(AggTrade<'a>),
    Mark(MarkPrice<'a>),
}
/// `{"stream": name, "data": event}`: the stream name selects the event's
/// structure, so the event is read once, into that structure.
struct Combined<'k, 'a> {
    /// The named stream, kept for the caller when the event is refused.
    kind: &'k Cell<Option<Kind>>,
    lifetime: PhantomData<&'a ()>,
}
impl<'de: 'a, 'a> Visitor<'de> for Combined<'_, 'a> {
    type Value = Wire<'a>;
    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a combined stream frame")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<Wire<'a>, A::Error> {
        let mut named = false;
        let mut wire = None;
        while let Some(key) = map.next_key_seed(Key(&["stream", "data"]))? {
            match key {
                Some("stream") => {
                    let name: &str = field(&mut map, "stream")?;
                    named = true;
                    self.kind.set(match name.split('@').nth(1) {
                        Some("bookTicker") => Some(Kind::BookTicker),
                        Some("depth") => Some(Kind::Depth),
                        Some("aggTrade") => Some(Kind::AggTrade),
                        Some("markPrice") => Some(Kind::MarkPrice),
                        _ => None,
                    });
                }
                Some("data") => {
                    wire = Some(match self.kind.get() {
                        Some(Kind::BookTicker) => Wire::Ticker(field(&mut map, "data")?),
                        Some(Kind::Depth) => Wire::Depth(field(&mut map, "data")?),
                        Some(Kind::AggTrade) => Wire::Trade(field(&mut map, "data")?),
                        Some(Kind::MarkPrice) => Wire::Mark(field(&mut map, "data")?),
                        None if named => {
                            return Err(de::Error::custom("field `stream`: not a subscribed stream"));
                        }
                        None => {
                            return Err(de::Error::custom("field `stream` must precede `data`"));
                        }
                    });
                }
                _ => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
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
    pub native_sequence: u64,
    pub native_parent: Option<u64>,
    pub first_sequence: Option<u64>,
    pub event_ms: Option<u64>,
    pub transaction_ms: Option<u64>,
}
/// What an event says, in the kernel's units.
#[derive(Debug, Clone)]
pub enum Content {
    Snapshot {
        sequence: u64,
        bids: Vec<Level>,
        asks: Vec<Level>,
    },
    Depth {
        first: u64,
        last: u64,
        parent: u64,
        bids: Vec<Level>,
        asks: Vec<Level>,
    },
    Trade(PublicTrade),
    /// The facts of a mark price update or a book ticker.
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
struct Hasher(Sha256);
impl Hasher {
    fn u64(&mut self, value: u64) {
        self.0.update(value.to_le_bytes());
    }
    fn i64(&mut self, value: i64) {
        self.0.update(value.to_le_bytes());
    }
    fn i128(&mut self, value: i128) {
        self.0.update(value.to_le_bytes());
    }
    fn option(&mut self, value: Option<u64>) {
        self.0.update([u8::from(value.is_some())]);
        self.u64(value.unwrap_or(0));
    }
    fn levels(&mut self, levels: &[Level]) {
        self.u64(levels.len() as u64);
        for level in levels {
            self.i64(level.price);
            self.i64(level.quantity);
        }
    }
}
fn identity(event: &Event) -> String {
    let mut hash = Hasher(Sha256::new());
    let source = &event.source;
    hash.0.update([match source.stream {
        PublicStream::DepthSnapshot => 1u8,
        PublicStream::DepthDelta => 2,
        PublicStream::AggregateTrade => 3,
        PublicStream::BookTicker => 4,
        PublicStream::ReferenceBookTicker => 5,
        PublicStream::Mark => 6,
    }]);
    hash.u64(source.native_sequence);
    hash.option(source.native_parent);
    hash.option(source.first_sequence);
    hash.option(source.event_ms);
    hash.option(source.transaction_ms);
    match &event.content {
        Content::Snapshot { bids, asks, .. } | Content::Depth { bids, asks, .. } => {
            hash.levels(bids);
            hash.levels(asks);
        }
        Content::Trade(trade) => {
            hash.i64(trade.side.into());
            hash.i64(trade.price);
            hash.i64(trade.quantity);
            hash.0.update([u8::from(trade.normal_quantity.is_some())]);
            hash.i64(trade.normal_quantity.unwrap_or(0));
            let (first, last) = trade.trade_ids.unwrap_or((0, 0));
            hash.u64(first);
            hash.u64(last);
        }
        Content::Facts(facts) => {
            for fact in facts {
                match fact {
                    Fact::Ticker(ticker) | Fact::ReferenceTicker(ticker) => {
                        hash.i64(ticker.bid);
                        hash.i64(ticker.bid_quantity);
                        hash.i64(ticker.ask);
                        hash.i64(ticker.ask_quantity);
                    }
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
    format!("{:x}", hash.0.finalize())
}
/// The contract a public session decodes for.
#[derive(Debug, Clone)]
pub struct Scope {
    instrument: String,
    units: Units,
    /// Symbol and grid of the reference market's book ticker.
    reference: Option<(String, Units)>,
}
impl Scope {
    pub fn new(identity: &Identity, units: Units) -> Self {
        Self {
            instrument: identity.instrument.clone(),
            units,
            reference: identity
                .reference_market
                .as_ref()
                .map(|reference| (reference.symbol.clone(), reference.units)),
        }
    }
    /// The typed frame of one combined-stream frame. `Err`: not JSON.
    pub fn frame(&self, raw: &str, receive_ns: u64) -> Result<PublicFrame> {
        let kind = Cell::new(None);
        let mut deserializer = serde_json::Deserializer::from_str(raw);
        let wire = deserializer
            .deserialize_map(Combined {
                kind: &kind,
                lifetime: PhantomData,
            })
            .and_then(|wire| deserializer.end().map(|()| wire));
        let event = match wire {
            Ok(Wire::Ticker(ticker)) => self.ticker(&ticker, receive_ns),
            Ok(Wire::Depth(depth)) => self.depth(&depth),
            Ok(Wire::Trade(trade)) => self.trade(&trade, receive_ns),
            Ok(Wire::Mark(mark)) => self.mark(&mark, receive_ns),
            // JSON, but not the documented event. A depth event that cannot
            // be read leaves the book unknown.
            Err(e) if e.is_data() && kind.get() == Some(Kind::Depth) => {
                Err(Reject::Book(e.to_string()))
            }
            Err(e) if e.is_data() => Err(Reject::Frame(e.to_string())),
            Err(_) => return Err("invalid websocket JSON".into()),
        };
        Ok(Self::finish(raw.as_bytes(), event))
    }
    /// The typed frame of a REST depth snapshot. `Err`: not JSON.
    pub fn snapshot(&self, raw: &[u8]) -> Result<PublicFrame> {
        let event = match serde_json::from_slice::<DepthSnapshot<'_>>(raw) {
            Ok(snapshot) => (|| {
                Ok(Event {
                    source: Source {
                        stream: PublicStream::DepthSnapshot,
                        native_sequence: snapshot.last_update_id,
                        native_parent: None,
                        first_sequence: None,
                        event_ms: snapshot.event_ms,
                        transaction_ms: snapshot.transaction_ms,
                    },
                    content: Content::Snapshot {
                        sequence: snapshot.last_update_id,
                        bids: self.levels("bids", &snapshot.bids)?,
                        asks: self.levels("asks", &snapshot.asks)?,
                    },
                })
            })(),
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
    fn levels(&self, key: &str, levels: &[(&str, &str)]) -> std::result::Result<Vec<Level>, Reject> {
        levels
            .iter()
            .map(|(price, quantity)| {
                Ok(Level {
                    price: atoms(price, self.units.price_decimals)?,
                    quantity: atoms(quantity, self.units.quantity_decimals)?,
                })
            })
            .collect::<Result<_>>()
            .map_err(|e| Reject::Book(format!("field `{key}`: {e}")))
    }
    fn depth(&self, depth: &DepthUpdate<'_>) -> std::result::Result<Event, Reject> {
        if depth.event != "depthUpdate" {
            return Err(Reject::Book("field `e`: not a depth update".into()));
        }
        if depth.first > depth.last {
            return Err(Reject::Book("fields `U`, `u`: invalid depth event".into()));
        }
        if depth.symbol != self.instrument {
            return Err(Reject::Book("foreign Binance product".into()));
        }
        Ok(Event {
            source: Source {
                stream: PublicStream::DepthDelta,
                native_sequence: depth.last,
                native_parent: Some(depth.parent),
                first_sequence: Some(depth.first),
                event_ms: Some(depth.event_ms),
                transaction_ms: Some(depth.transaction_ms),
            },
            content: Content::Depth {
                first: depth.first,
                last: depth.last,
                parent: depth.parent,
                bids: self.levels("b", &depth.bids)?,
                asks: self.levels("a", &depth.asks)?,
            },
        })
    }
    /// One observed print: not latent order counts.
    fn trade(&self, trade: &AggTrade<'_>, receive_ns: u64) -> std::result::Result<Event, Reject> {
        if trade.event != "aggTrade" {
            return Err(Reject::Frame("field `e`: not an aggregate trade".into()));
        }
        // A foreign symbol invalidates the book: the connection is suspect.
        if trade.symbol != self.instrument {
            return Err(Reject::Book("foreign Binance aggregate trade".into()));
        }
        let amount = |key: &str, text: &str, decimals: u8| {
            atoms(text, decimals).map_err(|e| Reject::Frame(format!("field `{key}`: {e}")))
        };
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
                native_parent: None,
                first_sequence: None,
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
                native_parent: None,
                first_sequence: None,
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
        // Reference atoms use the reference instrument grid. They never
        // enter the order book, quantity grid or execution ledger.
        let (stream, units) = match &self.reference {
            Some((symbol, units)) if ticker.symbol == symbol => {
                (PublicStream::ReferenceBookTicker, units)
            }
            _ if ticker.symbol == self.instrument => (PublicStream::BookTicker, &self.units),
            _ => return Err(Reject::Book("foreign Binance book ticker".into())),
        };
        let amount = |key: &str, text: &str, decimals: u8| {
            atoms(text, decimals).map_err(|e| Reject::Frame(format!("field `{key}`: {e}")))
        };
        let touch = Ticker {
            bid: amount("b", ticker.bid, units.price_decimals)?,
            bid_quantity: amount("B", ticker.bid_quantity, units.quantity_decimals)?,
            ask: amount("a", ticker.ask, units.price_decimals)?,
            ask_quantity: amount("A", ticker.ask_quantity, units.quantity_decimals)?,
            receive_ns,
        };
        Ok(Event {
            source: Source {
                stream,
                native_sequence: ticker.update_id,
                native_parent: None,
                first_sequence: None,
                event_ms: Some(ticker.event_ms),
                transaction_ms: Some(ticker.transaction_ms),
            },
            content: Content::Facts(vec![if stream == PublicStream::ReferenceBookTicker {
                Fact::ReferenceTicker(touch)
            } else {
                Fact::Ticker(touch)
            }]),
        })
    }
}
