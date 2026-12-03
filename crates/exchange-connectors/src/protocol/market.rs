//! Public frames: one pass from the wire bytes to the stream's typed
//! content. Field precision is independent of order-entry filters.
//!
//! `Envelope::parse` reads a frame once into the keys the public streams
//! document (`Payload`); `Scope::frame` builds from it the source identity
//! and the typed content the kernel commits. Both run on the stream worker.
//! What depends on the book or on the ingress epoch (snapshot bridge,
//! parent sequence, duplicates) is decided by `market::MarketAdapter` on the
//! event thread, from the typed frame alone.
use crate::protocol::wire::{self, Item, Row};
use crate::{Result, hash, wide_atoms};
use mm_core::{
    Units,
    facts::{FundingForecast, Level, OfficialMark, PublicTrade, Ticker},
    input::{Fact, PublicStream},
    joint::controller::Identity,
};
use serde::de::{self, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fmt, marker::PhantomData};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Exact {
    pub atoms: i128,
    pub scale: u8,
}
impl Exact {
    pub fn parse(raw: &str) -> Result<Self> {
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
    pub fn scaled(self, scale: u8) -> Result<i128> {
        if scale > 18 || scale < self.scale {
            return Err("inexact scale conversion".into());
        }
        self.atoms
            .checked_mul(10_i128.pow(u32::from(scale - self.scale)))
            .ok_or("decimal overflow".into())
    }
    pub fn compare(self, other: Self) -> Result<std::cmp::Ordering> {
        let scale = self.scale.max(other.scale);
        Ok(self.scaled(scale)?.cmp(&other.scaled(scale)?))
    }
    pub fn checked_add(self, other: Self) -> Result<Self> {
        let scale = self.scale.max(other.scale);
        Ok(Self {
            atoms: self
                .scaled(scale)?
                .checked_add(other.scaled(scale)?)
                .ok_or("decimal sum overflow")?,
            scale,
        })
    }
}

/// The keys the public streams and the depth snapshot document, in byte
/// order (the order of the normalized payload).
const KEYS: [&str; 24] = [
    "A", "B", "E", "P", "T", "U", "a", "ap", "asks", "b", "bids", "e", "f", "i", "l",
    "lastUpdateId", "m", "nq", "p", "pu", "q", "r", "s", "u",
];
/// The fields of one public event. A documented key has its slot; any other
/// key is kept, so the normalized payload is that of the whole event.
#[derive(Debug, Default)]
pub struct Payload<'a> {
    slots: [Option<Item<'a>>; 24],
    extra: BTreeMap<String, Item<'a>>,
}
impl<'a> Payload<'a> {
    pub fn get(&self, key: &str) -> Option<&Item<'a>> {
        match KEYS.binary_search(&key) {
            Ok(slot) => self.slots[slot].as_ref(),
            Err(_) => self.extra.get(key),
        }
    }
    fn str(&self, key: &str) -> Option<&str> {
        self.get(key).and_then(Item::as_str)
    }
    fn u64(&self, key: &str) -> Option<u64> {
        self.get(key).and_then(Item::as_u64)
    }
    /// The event as normalized JSON (`wire`): what identifies it apart from
    /// its wrapper and its receipt.
    fn normalized(&self, capacity: usize) -> Vec<u8> {
        let mut entries: Vec<(&str, &Item<'a>)> = KEYS
            .iter()
            .zip(&self.slots)
            .filter_map(|(key, item)| item.as_ref().map(|item| (*key, item)))
            .chain(self.extra.iter().map(|(key, item)| (key.as_str(), item)))
            .collect();
        entries.sort_unstable_by_key(|(key, _)| *key);
        let mut out = Vec::with_capacity(capacity);
        wire::write_object(entries.into_iter(), &mut out);
        out
    }
}
enum Key {
    Slot(usize),
    /// `data`: the event of a combined stream frame.
    Data,
    Extra(String),
}
struct KeyVisitor;
impl Visitor<'_> for KeyVisitor {
    type Value = Key;
    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("an object key")
    }
    fn visit_str<E: de::Error>(self, key: &str) -> std::result::Result<Key, E> {
        Ok(match KEYS.binary_search(&key) {
            Ok(slot) => Key::Slot(slot),
            Err(_) if key == "data" => Key::Data,
            Err(_) => Key::Extra(key.to_owned()),
        })
    }
}
impl<'de> Deserialize<'de> for Key {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        deserializer.deserialize_str(KeyVisitor)
    }
}
/// One frame: its own fields and, on a combined stream, the event under
/// `data`.
#[derive(Debug, Default)]
pub struct Envelope<'a> {
    top: Payload<'a>,
    data: Option<Payload<'a>>,
}
struct EnvelopeVisitor<'a> {
    /// Reading the value of `data`: a `data` key inside it is a field.
    nested: bool,
    lifetime: PhantomData<&'a ()>,
}
impl<'de: 'a, 'a> Visitor<'de> for EnvelopeVisitor<'a> {
    type Value = Envelope<'a>;
    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a JSON value")
    }
    // A frame, or a `data`, that is not an object has no fields.
    fn visit_unit<E: de::Error>(self) -> std::result::Result<Envelope<'a>, E> {
        Ok(Envelope::default())
    }
    fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Envelope<'a>, E> {
        Ok(Envelope::default())
    }
    fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Envelope<'a>, E> {
        Ok(Envelope::default())
    }
    fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Envelope<'a>, E> {
        Ok(Envelope::default())
    }
    fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Envelope<'a>, E> {
        Ok(Envelope::default())
    }
    fn visit_str<E: de::Error>(self, _: &str) -> std::result::Result<Envelope<'a>, E> {
        Ok(Envelope::default())
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<Envelope<'a>, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(Envelope::default())
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<Envelope<'a>, A::Error> {
        let mut envelope = Envelope::default();
        // A repeated key keeps its last value, as in `serde_json::Value`.
        while let Some(key) = map.next_key::<Key>()? {
            match key {
                Key::Slot(slot) => envelope.top.slots[slot] = Some(map.next_value()?),
                Key::Data if self.nested => {
                    envelope.top.extra.insert("data".to_owned(), map.next_value()?);
                }
                Key::Data => {
                    let data = map.next_value_seed(EnvelopeVisitor {
                        nested: true,
                        lifetime: PhantomData,
                    })?;
                    envelope.data = Some(data.top);
                }
                Key::Extra(key) => {
                    envelope.top.extra.insert(key, map.next_value()?);
                }
            }
        }
        Ok(envelope)
    }
}
impl<'de: 'a, 'a> de::DeserializeSeed<'de> for EnvelopeVisitor<'a> {
    type Value = Envelope<'a>;
    fn deserialize<D: Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> std::result::Result<Envelope<'a>, D::Error> {
        deserializer.deserialize_any(self)
    }
}
impl<'a> Envelope<'a> {
    /// The single parse of a frame. `Err`: not JSON.
    pub fn parse(raw: &'a str) -> std::result::Result<Self, serde_json::Error> {
        let mut deserializer = serde_json::Deserializer::from_str(raw);
        let envelope = de::DeserializeSeed::deserialize(
            EnvelopeVisitor {
                nested: false,
                lifetime: PhantomData,
            },
            &mut deserializer,
        )?;
        deserializer.end()?;
        Ok(envelope)
    }
    /// The event: under `data` on a combined stream, else the frame itself.
    pub fn payload(&self) -> &Payload<'a> {
        self.data.as_ref().unwrap_or(&self.top)
    }
    fn event(&self) -> Option<&Item<'a>> {
        self.top.extra.get("event")
    }
    /// The frame ends its subscription: a rejected subscription, or the
    /// Binance `listenKeyExpired` event, after which "no more user data event
    /// will be updated ... until a new valid listenKey used".
    /// <https://developers.binance.com/docs/derivatives/usds-margined-futures/user-data-streams/Event-User-Data-Stream-Expired>
    pub fn subscription_ended(&self) -> bool {
        self.payload().str("e") == Some("listenKeyExpired")
            || matches!(
                self.event().and_then(Item::as_str),
                Some("error" | "subscribed_failed")
            )
    }
    pub fn subscription_withdrawn(&self) -> bool {
        matches!(
            self.event().and_then(Item::as_str),
            Some("unsubscribed" | "unsubscribed_failed")
        )
    }
    /// Acknowledgements, notices and the heartbeat feed prove the connection
    /// alive and say nothing about the book: transport evidence only.
    pub fn transport_only(&self) -> bool {
        self.event().is_some()
            || self.top.extra.get("feed").and_then(Item::as_str) == Some("heartbeat")
    }
}

/// Why a public frame was refused. Only `Book` invalidates the order book;
/// `Frame` is a malformed non-book message that is reported and dropped.
#[derive(Debug, Clone)]
pub enum Reject {
    Book(String),
    Frame(String),
}
impl From<String> for Reject {
    fn from(e: String) -> Self {
        Self::Book(e)
    }
}
impl From<&str> for Reject {
    fn from(e: &str) -> Self {
        Self::Book(e.into())
    }
}
fn frame<T>(result: Result<T>) -> std::result::Result<T, Reject> {
    result.map_err(Reject::Frame)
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
    /// Hash of the normalized event (`Payload::normalized`).
    pub payload_sha256: String,
}
/// What an event says, as far as it can be read without the book. A level
/// list is kept with its own conversion result: the book's sequence checks
/// come first and may skip the event unread.
#[derive(Debug, Clone)]
pub enum Content {
    Snapshot {
        sequence: u64,
        /// Bids, asks.
        levels: Result<(Vec<Level>, Vec<Level>)>,
    },
    Depth {
        first: u64,
        last: u64,
        parent: u64,
        bids: Result<Vec<Level>>,
        asks: Result<Vec<Level>>,
    },
    Trade(PublicTrade),
    /// The facts of a mark price update or a book ticker.
    Facts(Vec<Fact>),
}
/// One public frame, decoded once, off the event thread.
#[derive(Debug, Clone)]
pub struct PublicFrame {
    /// Receive time stamped on the frame's facts.
    pub receive_ns: u64,
    pub raw_sha256: String,
    pub source: Result<Source>,
    pub content: std::result::Result<Content, Reject>,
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
                .map(|reference| (reference.symbol.clone(), reference.units.clone())),
        }
    }
    /// The typed frame of `envelope`, the parse of `raw`.
    pub fn frame(&self, raw: &[u8], envelope: &Envelope<'_>, receive_ns: u64) -> PublicFrame {
        let payload = envelope.payload();
        PublicFrame {
            receive_ns,
            raw_sha256: hash(raw),
            // Capacity hint: the normalized event is about the frame's size.
            source: self.source(payload, raw.len()),
            content: self.content(payload, receive_ns),
        }
    }
    fn reference_ticker(&self, v: &Payload<'_>) -> Option<&Units> {
        let (symbol, units) = self.reference.as_ref()?;
        (v.str("s") == Some(symbol.as_str())
            && matches!(v.str("e"), Some("bookTicker") | None)
            && v.u64("u").is_some())
        .then_some(units)
    }
    fn source(&self, v: &Payload<'_>, capacity: usize) -> Result<Source> {
        let reference = self.reference_ticker(v).is_some();
        if !reference && v.str("s").is_some_and(|s| s != self.instrument) {
            return Err("foreign public source symbol".into());
        }
        let (stream, native_sequence, native_parent, first_sequence) =
            if let Some(id) = v.u64("lastUpdateId") {
                (PublicStream::DepthSnapshot, id, None, None)
            } else {
                match v.str("e") {
                    Some("depthUpdate") => (
                        PublicStream::DepthDelta,
                        v.u64("u").ok_or("missing final depth sequence")?,
                        v.u64("pu"),
                        v.u64("U"),
                    ),
                    Some("aggTrade") => (
                        PublicStream::AggregateTrade,
                        v.u64("a").ok_or("missing aggregate trade identity")?,
                        None,
                        None,
                    ),
                    Some("markPriceUpdate") => (
                        PublicStream::Mark,
                        v.u64("E").ok_or("missing mark event time")?,
                        None,
                        None,
                    ),
                    Some("bookTicker") | None if v.u64("u").is_some() => (
                        if reference {
                            PublicStream::ReferenceBookTicker
                        } else {
                            PublicStream::BookTicker
                        },
                        v.u64("u").ok_or("missing ticker update identity")?,
                        None,
                        None,
                    ),
                    _ => return Err("unsupported public observation".into()),
                }
            };
        Ok(Source {
            stream,
            native_sequence,
            native_parent,
            first_sequence,
            event_ms: v.u64("E"),
            // `T` of a mark price update is the next funding time.
            transaction_ms: if stream == PublicStream::Mark {
                None
            } else {
                v.u64("T")
            },
            payload_sha256: hash(&v.normalized(capacity)),
        })
    }
    /// Levels of a REST depth snapshot: `[price, quantity]`, each a decimal
    /// string or number.
    fn snapshot_levels(&self, item: Option<&Item<'_>>) -> Result<Vec<Level>> {
        let Some(Item::Rows(rows)) = item else {
            return Err("missing book levels".into());
        };
        fn scalar<'r, 'a>(row: Option<&'r Row<'a>>) -> Option<&'r Item<'a>> {
            match row {
                Some(Row::Other(item)) => Some(item),
                _ => None,
            }
        }
        rows.iter()
            .map(|row| match row {
                Row::Pair(price, quantity) => Ok(Level {
                    price: mm_core::atoms(price, self.units.price_decimals)?,
                    quantity: mm_core::atoms(quantity, self.units.quantity_decimals)?,
                }),
                Row::Other(Item::Rows(fields)) => Ok(Level {
                    price: wire::decimal(scalar(fields.first()), self.units.price_decimals)?,
                    quantity: wire::decimal(scalar(fields.get(1)), self.units.quantity_decimals)?,
                }),
                Row::Other(_) => Err("missing exact decimal".into()),
            })
            .collect()
    }
    /// Levels of a depth update: `["price","quantity"]` exactly.
    fn depth_levels(&self, rows: &[Row<'_>]) -> Result<Vec<Level>> {
        rows.iter()
            .map(|row| match row {
                Row::Pair(price, quantity) => Ok(Level {
                    price: mm_core::atoms(price, self.units.price_decimals)?,
                    quantity: mm_core::atoms(quantity, self.units.quantity_decimals)?,
                }),
                Row::Other(_) => Err("invalid depth event".into()),
            })
            .collect()
    }
    fn trade(&self, v: &Payload<'_>, receive_ns: u64) -> Result<PublicTrade> {
        let trade = AggTrade::from_payload(v)?;
        if trade.symbol != self.instrument {
            return Err("foreign Binance aggregate trade".into());
        }
        Ok(PublicTrade {
            trade_id: trade.id,
            side: if trade.buyer_is_maker { -1 } else { 1 },
            price: trade.price_atoms(self.units.price_decimals)?,
            quantity: trade.quantity_atoms(self.units.quantity_decimals)?,
            normal_quantity: trade.normal_quantity_atoms(self.units.quantity_decimals)?,
            receive_ns,
            trade_ids: Some((trade.first_trade_id, trade.last_trade_id)),
        })
    }
    fn content(&self, v: &Payload<'_>, receive_ns: u64) -> std::result::Result<Content, Reject> {
        // Binance USDⓈ-M perpetual public streams.
        // Depth snapshot (REST) carries lastUpdateId/bids/asks.
        if let Some(sequence) = v.u64("lastUpdateId") {
            let levels = self
                .snapshot_levels(v.get("bids"))
                .and_then(|bids| Ok((bids, self.snapshot_levels(v.get("asks"))?)));
            return Ok(Content::Snapshot { sequence, levels });
        }
        let event = v.str("e");
        // Depth update delta carries e=depthUpdate and U/u. Every documented
        // field is required as documented.
        if event == Some("depthUpdate") {
            let (
                Some(symbol),
                Some(first),
                Some(last),
                Some(parent),
                Some(_),
                Some(_),
                Some(Item::Rows(bids)),
                Some(Item::Rows(asks)),
            ) = (
                v.str("s"),
                v.u64("U"),
                v.u64("u"),
                v.u64("pu"),
                v.u64("E"),
                v.u64("T"),
                v.get("b"),
                v.get("a"),
            )
            else {
                return Err("invalid depth event".into());
            };
            let pairs = |rows: &[Row<'_>]| rows.iter().all(|row| matches!(row, Row::Pair(..)));
            if !pairs(bids) || !pairs(asks) || first > last {
                return Err("invalid depth event".into());
            }
            if symbol != self.instrument {
                return Err("foreign Binance product".into());
            }
            return Ok(Content::Depth {
                first,
                last,
                parent,
                bids: self.depth_levels(bids),
                asks: self.depth_levels(asks),
            });
        }
        // Everything below is a non-book stream: a malformed frame is
        // reported without invalidating the book. A foreign symbol still
        // invalidates it, because the connection itself is then suspect.
        // Aggregated trade: e=aggTrade. Not latent order counts; one observed print.
        if event == Some("aggTrade") {
            if v.str("s").is_some_and(|s| s != self.instrument) {
                return Err("foreign Binance aggregate trade".into());
            }
            return Ok(Content::Trade(frame(self.trade(v, receive_ns))?));
        }
        // Mark price update: e=markPriceUpdate. T is next funding time, not a trade clock.
        if event == Some("markPriceUpdate") {
            let mark = frame(Mark::from_payload(v))?;
            if mark.symbol != self.instrument {
                return Err("foreign Binance mark price".into());
            }
            // Mark and index prices are published with more digits than the
            // price grid; they are never order prices. The Mark keeps the
            // venue's digits for valuation. The index is read only for its
            // presence and freshness, so it keeps the atom alone.
            let decimals = self.units.price_decimals;
            let venue = |price: Exact| {
                OfficialMark::from_venue(price.atoms, price.scale, decimals, receive_ns)
            };
            return Ok(Content::Facts(vec![
                Fact::OfficialMark(frame(venue(mark.price))?),
                Fact::ReferencePrice(OfficialMark {
                    residual: None,
                    ..frame(venue(mark.index))?
                }),
                Fact::FundingForecast(FundingForecast {
                    rate_atoms: mark.funding_rate.atoms,
                    rate_scale: mark.funding_rate.scale,
                    next_funding_ms: mark.next_funding_ms,
                    event_ms: mark.event_ms,
                    receive_ns,
                }),
            ]));
        }
        // Book ticker: u, s, b, B, a, A. Best bid/ask touch.
        if v.u64("u").is_some() && v.str("s").is_some() {
            let ticker = |units: &Units| -> std::result::Result<Ticker, Reject> {
                Ok(Ticker {
                    bid: frame(wire::decimal(v.get("b"), units.price_decimals))?,
                    bid_quantity: frame(wire::decimal(v.get("B"), units.quantity_decimals))?,
                    ask: frame(wire::decimal(v.get("a"), units.price_decimals))?,
                    ask_quantity: frame(wire::decimal(v.get("A"), units.quantity_decimals))?,
                    receive_ns,
                })
            };
            if let Some(units) = self.reference_ticker(v) {
                // Reference atoms use the reference instrument grid. They never
                // enter the order book, quantity grid or execution ledger.
                return Ok(Content::Facts(vec![Fact::ReferenceTicker(ticker(units)?)]));
            }
            if v.str("s") != Some(self.instrument.as_str()) {
                return Err("foreign Binance book ticker".into());
            }
            return Ok(Content::Facts(vec![Fact::Ticker(ticker(&self.units)?)]));
        }
        Err(Reject::Frame("unsupported Binance public event".into()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AggTrade {
    pub symbol: String,
    pub id: u64,
    pub first_trade_id: u64,
    pub last_trade_id: u64,
    pub price: Exact,
    pub total_quantity: Exact,
    pub normal_quantity: Option<Exact>,
    pub buyer_is_maker: bool,
    pub event_ms: u64,
    pub transaction_ms: u64,
}
impl AggTrade {
    fn from_payload(v: &Payload<'_>) -> Result<Self> {
        let event = v.str("e").ok_or("missing aggregate trade event")?;
        if event != "aggTrade" {
            return Err("not an aggregate trade event".into());
        }
        let symbol = v
            .str("s")
            .ok_or("missing aggregate trade symbol")?
            .to_owned();
        let trade = Self {
            symbol,
            id: integer(v, "a")?,
            first_trade_id: integer(v, "f")?,
            last_trade_id: integer(v, "l")?,
            price: decimal(v, "p")?,
            total_quantity: decimal(v, "q")?,
            normal_quantity: optional_decimal(v, "nq")?,
            buyer_is_maker: v
                .get("m")
                .and_then(Item::as_bool)
                .ok_or("invalid maker direction")?,
            event_ms: integer(v, "E")?,
            transaction_ms: integer(v, "T")?,
        };
        if trade.price.atoms <= 0
            || trade.total_quantity.atoms <= 0
            || trade.first_trade_id > trade.last_trade_id
            || trade.normal_quantity.is_some_and(|q| q.atoms < 0)
            || trade
                .normal_quantity
                .map(|q| q.compare(trade.total_quantity))
                .transpose()?
                .is_some_and(|x| x.is_gt())
        {
            return Err("invalid aggregate trade".into());
        }
        Ok(trade)
    }
    fn price_atoms(&self, scale: u8) -> Result<i64> {
        self.price
            .scaled(scale)
            .and_then(|n| i64::try_from(n).map_err(|_| "overflow".into()))
    }
    fn quantity_atoms(&self, scale: u8) -> Result<i64> {
        self.total_quantity
            .scaled(scale)
            .and_then(|n| i64::try_from(n).map_err(|_| "overflow".into()))
    }
    fn normal_quantity_atoms(&self, scale: u8) -> Result<Option<i64>> {
        self.normal_quantity
            .map(|quantity| {
                quantity
                    .scaled(scale)
                    .and_then(|atoms| i64::try_from(atoms).map_err(|_| "overflow".into()))
            })
            .transpose()
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mark {
    pub symbol: String,
    pub price: Exact,
    pub index: Exact,
    pub estimated_settle: Option<Exact>,
    pub funding_rate: Exact,
    pub moving_average: Option<Exact>,
    pub event_ms: u64,
    // T on this stream is a future funding time, NOT a transaction timestamp.
    pub next_funding_ms: u64,
}
impl Mark {
    fn from_payload(v: &Payload<'_>) -> Result<Self> {
        let event = v.str("e").ok_or("missing mark price event")?;
        if event != "markPriceUpdate" {
            return Err("not a mark price update event".into());
        }
        let symbol = v.str("s").ok_or("missing mark price symbol")?.to_owned();
        let mark = Self {
            symbol,
            price: decimal(v, "p")?,
            index: decimal(v, "i")?,
            estimated_settle: optional_decimal(v, "P")?,
            funding_rate: decimal(v, "r")?,
            moving_average: optional_decimal(v, "ap")?,
            event_ms: integer(v, "E")?,
            next_funding_ms: integer(v, "T")?,
        };
        if mark.price.atoms <= 0
            || mark.index.atoms <= 0
            || mark.estimated_settle.is_some_and(|p| p.atoms < 0)
            || mark.moving_average.is_some_and(|p| p.atoms < 0)
        {
            return Err("invalid mark/index observation".into());
        }
        Ok(mark)
    }
}
fn integer(v: &Payload<'_>, key: &str) -> Result<u64> {
    v.u64(key).ok_or(format!("missing/invalid {key}"))
}
fn decimal(v: &Payload<'_>, key: &str) -> Result<Exact> {
    Exact::parse(v.str(key).ok_or(format!("missing/invalid {key}"))?)
}
fn optional_decimal(v: &Payload<'_>, key: &str) -> Result<Option<Exact>> {
    v.get(key).map(|_| decimal(v, key)).transpose()
}

#[cfg(test)]
mod tests {
    use super::Envelope;

    /// The normalized event is the JSON `serde_json` writes for the
    /// `serde_json::Value` of the same event: the payload identity that was
    /// committed before the single typed decode (`hash(to_vec(value))`).
    #[test]
    fn normalized_event_is_the_serde_json_value_text() {
        for raw in [
            r#"{"stream":"solusdc@bookTicker","data":{"e":"bookTicker","u":9216041011338,"s":"SOLUSDC","b":"151.2300","B":"12.50","a":"151.2400","A":"3.07","T":1764633600123,"E":1764633600124}}"#,
            r#"{"stream":"solusdc@depth@100ms","data":{"e":"depthUpdate","E":1764633600201,"T":1764633600199,"s":"SOLUSDC","U":101,"u":109,"pu":100,"b":[["151.2300","0.00"],["151.2200","41.10"]],"a":[["151.2400","7.00"]]}}"#,
            r#"{"stream":"solusdc@aggTrade","data":{"e":"aggTrade","E":1764633600301,"a":5933014,"s":"SOLUSDC","p":"151.2400","q":"1.25","nq":"1.00","f":100,"l":105,"T":1764633600300,"m":true}}"#,
            r#"{"stream":"solusdc@markPrice@1s","data":{"e":"markPriceUpdate","E":1764633601000,"s":"SOLUSDC","p":"151.23811234","ap":"151.2","P":"151.30000000","i":"151.24100000","r":"0.00010000","T":1764662400000}}"#,
            r#"{"lastUpdateId":109,"E":1764633600001,"T":1764633600000,"bids":[["151.2300","4.00"]],"asks":[["151.2400","7.00"]]}"#,
            // Unknown keys, escapes, numbers of every form, nesting, a
            // repeated key, irregular levels and insignificant whitespace.
            r#"{ "e":"bookTicker", "u":7, "u":8, "s":"SOLUSDC\n", "zz":{"k":[1,-2,3.50,1E5,-0,12345678901234567890,null,true],"a":{}},
                "b":[["1","2","3"],[4,"5"],"x",[["n","m"]]], "st":1.0e-2 }"#,
        ] {
            let envelope = Envelope::parse(raw).unwrap();
            let value: serde_json::Value = serde_json::from_str(raw).unwrap();
            let payload = value.get("data").unwrap_or(&value);
            assert_eq!(
                String::from_utf8(envelope.payload().normalized(raw.len())).unwrap(),
                serde_json::to_string(payload).unwrap(),
            );
        }
    }
}
