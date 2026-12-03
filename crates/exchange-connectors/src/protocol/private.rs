//! User data stream frames, read from the wire bytes into the event's own
//! structure, selected by the event type `e`. Only the fields the account
//! state machine consumes are named; every one may be absent, and what its
//! absence means is decided by `private::decode`. An event type this module
//! does not know is `Event::Unknown`, whatever its fields: it is never a
//! decode error.
//! <https://developers.binance.com/docs/derivatives/usds-margined-futures/user-data-streams>
use serde::de::{self, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;
use serde_json::value::RawValue;
use std::{borrow::Cow, fmt};

/// A string, borrowed from the frame unless it has an escape.
#[derive(Debug)]
pub struct Text<'a>(pub Cow<'a, str>);
struct TextVisitor;
impl<'de> Visitor<'de> for TextVisitor {
    type Value = Text<'de>;
    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a string")
    }
    fn visit_borrowed_str<E: de::Error>(self, value: &'de str) -> Result<Text<'de>, E> {
        Ok(Text(Cow::Borrowed(value)))
    }
    fn visit_str<E: de::Error>(self, value: &str) -> Result<Text<'de>, E> {
        Ok(Text(Cow::Owned(value.to_owned())))
    }
}
impl<'de: 'a, 'a> Deserialize<'de> for Text<'a> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_str(TextVisitor)
    }
}
/// An identifier the venue sends as a number in one event and as a string
/// in another: its decimal text.
#[derive(Debug)]
pub struct Id(pub String);
struct IdVisitor;
impl Visitor<'_> for IdVisitor {
    type Value = Id;
    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("an integer or a string")
    }
    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Id, E> {
        Ok(Id(value.to_string()))
    }
    fn visit_i64<E: de::Error>(self, value: i64) -> Result<Id, E> {
        Ok(Id(value.to_string()))
    }
    fn visit_str<E: de::Error>(self, value: &str) -> Result<Id, E> {
        Ok(Id(value.to_owned()))
    }
}
impl<'de> Deserialize<'de> for Id {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(IdVisitor)
    }
}
/// A time or a counter read where it is an unsigned integer, sent as a
/// number or as its decimal text; `None` for a value of any other kind.
/// Never a decode error: the event that needs the value says so.
#[derive(Debug, Default, Clone, Copy)]
pub struct Loose(pub Option<u64>);
struct LooseVisitor;
impl<'de> Visitor<'de> for LooseVisitor {
    type Value = Loose;
    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("any value")
    }
    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Loose, E> {
        Ok(Loose(Some(value)))
    }
    fn visit_i64<E: de::Error>(self, _: i64) -> Result<Loose, E> {
        Ok(Loose(None))
    }
    fn visit_f64<E: de::Error>(self, _: f64) -> Result<Loose, E> {
        Ok(Loose(None))
    }
    fn visit_bool<E: de::Error>(self, _: bool) -> Result<Loose, E> {
        Ok(Loose(None))
    }
    fn visit_unit<E: de::Error>(self) -> Result<Loose, E> {
        Ok(Loose(None))
    }
    fn visit_str<E: de::Error>(self, value: &str) -> Result<Loose, E> {
        Ok(Loose(value.parse().ok()))
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Loose, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(Loose(None))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Loose, A::Error> {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(Loose(None))
    }
}
impl<'de> Deserialize<'de> for Loose {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(LooseVisitor)
    }
}
/// Event time `E` and transaction time `T`.
#[derive(Debug, Default, Deserialize)]
pub struct Clock {
    #[serde(default, rename = "E")]
    pub event_ms: Loose,
    #[serde(default, rename = "T")]
    pub transaction_ms: Loose,
}
/// `o` of `ORDER_TRADE_UPDATE`.
#[derive(Debug, Default, Deserialize)]
pub struct Order<'a> {
    #[serde(borrow, default, rename = "s")]
    pub symbol: Option<Text<'a>>,
    #[serde(borrow, default, rename = "ps")]
    pub position_side: Option<Text<'a>>,
    #[serde(borrow, default, rename = "c")]
    pub client_id: Option<Text<'a>>,
    #[serde(default, rename = "i")]
    pub order_id: Option<Id>,
    #[serde(borrow, default, rename = "S")]
    pub side: Option<Text<'a>>,
    #[serde(borrow, default, rename = "p")]
    pub price: Option<Text<'a>>,
    #[serde(borrow, default, rename = "q")]
    pub quantity: Option<Text<'a>>,
    #[serde(borrow, default, rename = "z")]
    pub filled: Option<Text<'a>>,
    #[serde(borrow, default, rename = "x")]
    pub execution: Option<Text<'a>>,
    #[serde(borrow, default, rename = "X")]
    pub status: Option<Text<'a>>,
    #[serde(default, rename = "t")]
    pub trade_id: Option<Id>,
    #[serde(borrow, default, rename = "l")]
    pub last_quantity: Option<Text<'a>>,
    #[serde(borrow, default, rename = "L")]
    pub last_price: Option<Text<'a>>,
    #[serde(borrow, default, rename = "n")]
    pub fee: Option<Text<'a>>,
    #[serde(borrow, default, rename = "N")]
    pub fee_asset: Option<Text<'a>>,
    #[serde(default, rename = "m")]
    pub maker: Option<bool>,
    /// Order trade time.
    #[serde(default, rename = "T")]
    pub transaction_ms: Loose,
    /// Only an `AMENDMENT` execution requires it.
    #[serde(default, rename = "M")]
    pub modify_id: Loose,
}
/// `ORDER_TRADE_UPDATE`.
#[derive(Debug, Deserialize)]
pub struct OrderTradeUpdate<'a> {
    #[serde(default, rename = "E")]
    pub event_ms: Loose,
    #[serde(default, rename = "T")]
    pub transaction_ms: Loose,
    #[serde(borrow, default, rename = "o")]
    pub order: Option<Order<'a>>,
}
/// `TRADE_LITE`: the execution, in the event itself.
#[derive(Debug, Deserialize)]
pub struct TradeLite<'a> {
    #[serde(default, rename = "T")]
    pub transaction_ms: Loose,
    #[serde(default, rename = "E")]
    pub event_ms: Loose,
    #[serde(borrow, default, rename = "s")]
    pub symbol: Option<Text<'a>>,
    #[serde(borrow, default, rename = "c")]
    pub client_id: Option<Text<'a>>,
    #[serde(default, rename = "i")]
    pub order_id: Option<Id>,
    #[serde(borrow, default, rename = "S")]
    pub side: Option<Text<'a>>,
    #[serde(default, rename = "t")]
    pub trade_id: Option<Id>,
    #[serde(borrow, default, rename = "l")]
    pub last_quantity: Option<Text<'a>>,
    #[serde(borrow, default, rename = "L")]
    pub last_price: Option<Text<'a>>,
    #[serde(default, rename = "m")]
    pub maker: Option<bool>,
}
/// One entry of `a.B` of `ACCOUNT_UPDATE`.
#[derive(Debug, Deserialize)]
pub struct Balance<'a> {
    #[serde(borrow, default, rename = "a")]
    pub asset: Option<Text<'a>>,
    #[serde(borrow, default, rename = "wb")]
    pub wallet: Option<Text<'a>>,
    #[serde(borrow, default, rename = "bc")]
    pub change: Option<Text<'a>>,
}
/// One entry of `a.P` of `ACCOUNT_UPDATE`.
#[derive(Debug, Deserialize)]
pub struct Position<'a> {
    #[serde(borrow, default, rename = "s")]
    pub symbol: Option<Text<'a>>,
    #[serde(borrow, default, rename = "ps")]
    pub position_side: Option<Text<'a>>,
    #[serde(borrow, default, rename = "mt")]
    pub margin_type: Option<Text<'a>>,
    #[serde(borrow, default, rename = "pa")]
    pub amount: Option<Text<'a>>,
    #[serde(borrow, default, rename = "ep")]
    pub entry_price: Option<Text<'a>>,
}
/// `a` of `ACCOUNT_UPDATE`.
#[derive(Debug, Deserialize)]
pub struct Account<'a> {
    #[serde(borrow, default, rename = "m")]
    pub reason: Option<Text<'a>>,
    #[serde(borrow, default, rename = "B")]
    pub balances: Option<Vec<Balance<'a>>>,
    #[serde(borrow, default, rename = "P")]
    pub positions: Option<Vec<Position<'a>>>,
}
/// `ACCOUNT_UPDATE`.
#[derive(Debug, Deserialize)]
pub struct AccountUpdate<'a> {
    #[serde(default, rename = "E")]
    pub event_ms: Loose,
    #[serde(default, rename = "T")]
    pub transaction_ms: Loose,
    #[serde(borrow, default, rename = "a")]
    pub account: Option<Account<'a>>,
}
/// One user data event, by its type `e`. The events after `AccountUpdate`
/// carry nothing the account state machine reads beyond their occurrence:
/// `Session` decides what each one latches.
#[derive(Debug, Deserialize)]
#[serde(tag = "e")]
pub enum Event<'a> {
    #[serde(rename = "ORDER_TRADE_UPDATE")]
    OrderTradeUpdate(#[serde(borrow)] OrderTradeUpdate<'a>),
    #[serde(rename = "TRADE_LITE")]
    TradeLite(#[serde(borrow)] TradeLite<'a>),
    #[serde(rename = "ACCOUNT_UPDATE")]
    AccountUpdate(#[serde(borrow)] AccountUpdate<'a>),
    #[serde(rename = "MARGIN_CALL")]
    MarginCall(Clock),
    #[serde(rename = "ACCOUNT_CONFIG_UPDATE")]
    AccountConfigUpdate(Clock),
    #[serde(rename = "CONDITIONAL_ORDER_TRIGGER_REJECT")]
    ConditionalOrderTriggerReject(Clock),
    #[serde(rename = "STRATEGY_UPDATE")]
    StrategyUpdate(Clock),
    #[serde(rename = "GRID_UPDATE")]
    GridUpdate(Clock),
    #[serde(rename = "ALGO_UPDATE")]
    AlgoUpdate(Clock),
    /// "No more user data event will be updated ... until a new valid
    /// listenKey used": the subscription has ended.
    /// <https://developers.binance.com/docs/derivatives/usds-margined-futures/user-data-streams/Event-User-Data-Stream-Expired>
    #[serde(rename = "listenKeyExpired")]
    ListenKeyExpired,
    /// An event type not listed here.
    #[serde(other)]
    Unknown,
}
/// `{"stream", "data"}` around an event; a bare event has no `data`.
#[derive(Deserialize)]
struct Wrapper<'a> {
    #[serde(borrow, default)]
    data: Option<&'a RawValue>,
}
#[derive(Deserialize)]
struct Named<'a> {
    #[serde(borrow, rename = "e")]
    event: Text<'a>,
}
/// The text of the event of a frame: under `data` when the connection wraps
/// it, else the frame itself.
pub fn event_text(raw: &str) -> Result<&str, serde_json::Error> {
    Ok(serde_json::from_str::<Wrapper<'_>>(raw)?
        .data
        .map_or(raw, RawValue::get))
}
impl<'a> Event<'a> {
    /// The typed event of `text` (`event_text`).
    pub fn parse(text: &'a str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(text)
    }
}
/// The type `e` of an event `Event::parse` read as `Unknown`.
pub fn unknown_type(text: &str) -> Option<String> {
    serde_json::from_str::<Named<'_>>(text)
        .ok()
        .map(|named| named.event.0.into_owned())
}
