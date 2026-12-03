//! User data stream frames, read once from the wire bytes into the fields
//! the account state machine consumes. A field of another type refuses the
//! frame; a field that is absent is `None`, and what its absence means is
//! decided by `private::decode`, per event.
//! <https://developers.binance.com/docs/derivatives/usds-margined-futures/user-data-streams>
use serde::de::{self, Deserializer, Visitor};
use serde::Deserialize;
use std::{borrow::Cow, fmt};

/// An identifier or a time the venue sends as a number in one event and as
/// a string in another: its decimal text.
#[derive(Debug)]
pub struct Id(pub String);
impl Id {
    pub fn number(&self) -> Option<u64> {
        self.0.parse().ok()
    }
}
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
/// `o` of `ORDER_TRADE_UPDATE`.
#[derive(Debug, Default, Deserialize)]
pub struct Order<'a> {
    #[serde(borrow, default, rename = "s")]
    pub symbol: Option<Cow<'a, str>>,
    #[serde(borrow, default, rename = "ps")]
    pub position_side: Option<Cow<'a, str>>,
    #[serde(borrow, default, rename = "c")]
    pub client_id: Option<Cow<'a, str>>,
    #[serde(default, rename = "i")]
    pub order_id: Option<Id>,
    #[serde(borrow, default, rename = "S")]
    pub side: Option<Cow<'a, str>>,
    #[serde(borrow, default, rename = "p")]
    pub price: Option<Cow<'a, str>>,
    #[serde(borrow, default, rename = "q")]
    pub quantity: Option<Cow<'a, str>>,
    #[serde(borrow, default, rename = "z")]
    pub filled: Option<Cow<'a, str>>,
    #[serde(borrow, default, rename = "x")]
    pub execution: Option<Cow<'a, str>>,
    #[serde(borrow, default, rename = "X")]
    pub status: Option<Cow<'a, str>>,
    #[serde(default, rename = "t")]
    pub trade_id: Option<Id>,
    #[serde(borrow, default, rename = "l")]
    pub last_quantity: Option<Cow<'a, str>>,
    #[serde(borrow, default, rename = "L")]
    pub last_price: Option<Cow<'a, str>>,
    #[serde(borrow, default, rename = "n")]
    pub fee: Option<Cow<'a, str>>,
    #[serde(borrow, default, rename = "N")]
    pub fee_asset: Option<Cow<'a, str>>,
    #[serde(default, rename = "m")]
    pub maker: Option<bool>,
    #[serde(default, rename = "T")]
    pub transaction_ms: Option<u64>,
    #[serde(default, rename = "M")]
    pub modify_id: Option<Id>,
}
/// One entry of `a.B` of `ACCOUNT_UPDATE`.
#[derive(Debug, Deserialize)]
pub struct Balance<'a> {
    #[serde(borrow, default, rename = "a")]
    pub asset: Option<Cow<'a, str>>,
    #[serde(borrow, default, rename = "wb")]
    pub wallet: Option<Cow<'a, str>>,
    #[serde(borrow, default, rename = "bc")]
    pub change: Option<Cow<'a, str>>,
}
/// One entry of `a.P` of `ACCOUNT_UPDATE`.
#[derive(Debug, Deserialize)]
pub struct Position<'a> {
    #[serde(borrow, default, rename = "s")]
    pub symbol: Option<Cow<'a, str>>,
    #[serde(borrow, default, rename = "ps")]
    pub position_side: Option<Cow<'a, str>>,
    #[serde(borrow, default, rename = "mt")]
    pub margin_type: Option<Cow<'a, str>>,
    #[serde(borrow, default, rename = "pa")]
    pub amount: Option<Cow<'a, str>>,
    #[serde(borrow, default, rename = "ep")]
    pub entry_price: Option<Cow<'a, str>>,
}
/// `a` of `ACCOUNT_UPDATE`.
#[derive(Debug, Deserialize)]
pub struct Account<'a> {
    #[serde(borrow, default, rename = "m")]
    pub reason: Option<Cow<'a, str>>,
    #[serde(borrow, default, rename = "B")]
    pub balances: Option<Vec<Balance<'a>>>,
    #[serde(borrow, default, rename = "P")]
    pub positions: Option<Vec<Position<'a>>>,
}
/// One user data event. `TRADE_LITE` carries its execution in the event
/// itself; `ORDER_TRADE_UPDATE` under `o`; `ACCOUNT_UPDATE` under `a`.
#[derive(Debug, Deserialize)]
pub struct Event<'a> {
    #[serde(borrow, default, rename = "e")]
    pub event: Option<Cow<'a, str>>,
    #[serde(default, rename = "E")]
    pub event_ms: Option<Id>,
    #[serde(default, rename = "T")]
    pub transaction_ms: Option<Id>,
    #[serde(borrow, default, rename = "s")]
    pub symbol: Option<Cow<'a, str>>,
    #[serde(borrow, default, rename = "c")]
    pub client_id: Option<Cow<'a, str>>,
    #[serde(default, rename = "i")]
    pub order_id: Option<Id>,
    #[serde(borrow, default, rename = "S")]
    pub side: Option<Cow<'a, str>>,
    #[serde(default, rename = "t")]
    pub trade_id: Option<Id>,
    #[serde(borrow, default, rename = "l")]
    pub last_quantity: Option<Cow<'a, str>>,
    #[serde(borrow, default, rename = "L")]
    pub last_price: Option<Cow<'a, str>>,
    #[serde(default, rename = "m")]
    pub maker: Option<bool>,
    #[serde(borrow, default, rename = "o")]
    pub order: Option<Order<'a>>,
    #[serde(borrow, default, rename = "a")]
    pub account: Option<Account<'a>>,
    /// The event, when the connection wraps it as `{"stream", "data"}`.
    #[serde(borrow, default)]
    data: Option<Box<Event<'a>>>,
}
impl<'a> Event<'a> {
    /// The single parse of a frame: the event itself, or the event under
    /// `data`.
    pub fn parse(raw: &'a str) -> Result<Self, serde_json::Error> {
        let frame: Self = serde_json::from_str(raw)?;
        Ok(match frame.data {
            Some(event) => *event,
            None => frame,
        })
    }
    /// "No more user data event will be updated ... until a new valid
    /// listenKey used": the subscription has ended.
    /// <https://developers.binance.com/docs/derivatives/usds-margined-futures/user-data-streams/Event-User-Data-Stream-Expired>
    pub fn subscription_ended(&self) -> bool {
        self.event.as_deref() == Some("listenKeyExpired")
    }
}
