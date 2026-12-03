//! User data stream frames, read once from the wire bytes into the fields
//! the account state machine consumes. Every field is optional and keeps
//! the venue's own scalar: what a missing or mistyped field means is decided
//! by `private::decode`, per event, not by the parser.
//! <https://developers.binance.com/docs/derivatives/usds-margined-futures/user-data-streams>
use crate::protocol::wire::{Item, Nested, NestedRows};
use serde::Deserialize;

/// `o` of `ORDER_TRADE_UPDATE`.
#[derive(Debug, Default, Deserialize)]
pub struct Order<'a> {
    #[serde(borrow, default, rename = "s")]
    pub symbol: Option<Item<'a>>,
    #[serde(borrow, default, rename = "ps")]
    pub position_side: Option<Item<'a>>,
    #[serde(borrow, default, rename = "c")]
    pub client_id: Option<Item<'a>>,
    #[serde(borrow, default, rename = "i")]
    pub order_id: Option<Item<'a>>,
    #[serde(borrow, default, rename = "S")]
    pub side: Option<Item<'a>>,
    #[serde(borrow, default, rename = "p")]
    pub price: Option<Item<'a>>,
    #[serde(borrow, default, rename = "q")]
    pub quantity: Option<Item<'a>>,
    #[serde(borrow, default, rename = "z")]
    pub filled: Option<Item<'a>>,
    #[serde(borrow, default, rename = "x")]
    pub execution: Option<Item<'a>>,
    #[serde(borrow, default, rename = "X")]
    pub status: Option<Item<'a>>,
    #[serde(borrow, default, rename = "t")]
    pub trade_id: Option<Item<'a>>,
    #[serde(borrow, default, rename = "l")]
    pub last_quantity: Option<Item<'a>>,
    #[serde(borrow, default, rename = "L")]
    pub last_price: Option<Item<'a>>,
    #[serde(borrow, default, rename = "n")]
    pub fee: Option<Item<'a>>,
    #[serde(borrow, default, rename = "N")]
    pub fee_asset: Option<Item<'a>>,
    #[serde(borrow, default, rename = "m")]
    pub maker: Option<Item<'a>>,
    #[serde(borrow, default, rename = "T")]
    pub transaction_ms: Option<Item<'a>>,
    #[serde(borrow, default, rename = "M")]
    pub modify_id: Option<Item<'a>>,
}
/// One entry of `a.B` of `ACCOUNT_UPDATE`.
#[derive(Debug, Default, Deserialize)]
pub struct Balance<'a> {
    #[serde(borrow, default, rename = "a")]
    pub asset: Option<Item<'a>>,
    #[serde(borrow, default, rename = "wb")]
    pub wallet: Option<Item<'a>>,
    #[serde(borrow, default, rename = "bc")]
    pub change: Option<Item<'a>>,
}
/// One entry of `a.P` of `ACCOUNT_UPDATE`.
#[derive(Debug, Default, Deserialize)]
pub struct Position<'a> {
    #[serde(borrow, default, rename = "s")]
    pub symbol: Option<Item<'a>>,
    #[serde(borrow, default, rename = "ps")]
    pub position_side: Option<Item<'a>>,
    #[serde(borrow, default, rename = "mt")]
    pub margin_type: Option<Item<'a>>,
    #[serde(borrow, default, rename = "pa")]
    pub amount: Option<Item<'a>>,
    #[serde(borrow, default, rename = "ep")]
    pub entry_price: Option<Item<'a>>,
}
/// `a` of `ACCOUNT_UPDATE`.
#[derive(Debug, Default, Deserialize)]
pub struct Account<'a> {
    #[serde(borrow, default, rename = "m")]
    pub reason: Option<Item<'a>>,
    #[serde(borrow, default, rename = "B")]
    pub balances: Option<NestedRows<Balance<'a>>>,
    #[serde(borrow, default, rename = "P")]
    pub positions: Option<NestedRows<Position<'a>>>,
}
/// One user data event. `TRADE_LITE` carries its execution in the event
/// itself; `ORDER_TRADE_UPDATE` under `o`; `ACCOUNT_UPDATE` under `a`.
#[derive(Debug, Default, Deserialize)]
pub struct Event<'a> {
    #[serde(borrow, default, rename = "e")]
    pub event: Option<Item<'a>>,
    #[serde(borrow, default, rename = "E")]
    pub event_ms: Option<Item<'a>>,
    #[serde(borrow, default, rename = "T")]
    pub transaction_ms: Option<Item<'a>>,
    #[serde(borrow, default, rename = "s")]
    pub symbol: Option<Item<'a>>,
    #[serde(borrow, default, rename = "c")]
    pub client_id: Option<Item<'a>>,
    #[serde(borrow, default, rename = "i")]
    pub order_id: Option<Item<'a>>,
    #[serde(borrow, default, rename = "S")]
    pub side: Option<Item<'a>>,
    #[serde(borrow, default, rename = "t")]
    pub trade_id: Option<Item<'a>>,
    #[serde(borrow, default, rename = "l")]
    pub last_quantity: Option<Item<'a>>,
    #[serde(borrow, default, rename = "L")]
    pub last_price: Option<Item<'a>>,
    #[serde(borrow, default, rename = "m")]
    pub maker: Option<Item<'a>>,
    #[serde(borrow, default, rename = "o")]
    pub order: Option<Nested<Order<'a>>>,
    #[serde(borrow, default, rename = "a")]
    pub account: Option<Nested<Account<'a>>>,
    /// A subscription notice of the transport, on the frame itself.
    #[serde(borrow, default, rename = "event")]
    notice: Option<Item<'a>>,
    /// The event of a wrapped frame. Present whatever its kind: a `data`
    /// that is not an object is an event without fields.
    #[serde(borrow, default, deserialize_with = "present")]
    data: Option<Nested<Box<Event<'a>>>>,
}
fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> std::result::Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}
/// One frame: the event itself, or the event under `data`.
#[derive(Debug)]
pub struct Frame<'a>(Event<'a>);
impl<'a> Frame<'a> {
    /// The single parse of a frame.
    pub fn parse(raw: &'a str) -> std::result::Result<Self, serde_json::Error> {
        serde_json::from_str(raw).map(Self)
    }
    /// The event: under `data` when the frame has one, else the frame itself.
    pub fn event(&self) -> Option<&Event<'a>> {
        match &self.0.data {
            Some(Nested(data)) => data.as_deref(),
            None => Some(&self.0),
        }
    }
    /// The frame ends its subscription (see
    /// `market::Envelope::subscription_ended`).
    pub fn subscription_ended(&self) -> bool {
        self.event()
            .and_then(|event| event.event.as_ref())
            .and_then(Item::as_str)
            == Some("listenKeyExpired")
            || matches!(
                self.0.notice.as_ref().and_then(Item::as_str),
                Some("error" | "subscribed_failed")
            )
    }
}
