//! Public observations. Field precision is independent of order-entry filters.
use crate::protocol::DepthDelta;
use crate::{Result, wide_atoms};
use serde::{Deserialize, Serialize};
use serde_json::Value;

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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    pub fn parse(raw: &[u8]) -> Result<Self> {
        let wrapper: serde_json::Value = serde_json::from_slice(raw).map_err(|e| e.to_string())?;
        let v = wrapper.get("data").unwrap_or(&wrapper);
        let event = v["e"].as_str().ok_or("missing aggregate trade event")?;
        if event != "aggTrade" {
            return Err("not an aggregate trade event".into());
        }
        let symbol = v["s"]
            .as_str()
            .ok_or("missing aggregate trade symbol")?
            .to_owned();
        Ok(Self {
            symbol,
            id: integer(v, "a")?,
            first_trade_id: integer(v, "f")?,
            last_trade_id: integer(v, "l")?,
            price: decimal(v, "p")?,
            total_quantity: decimal(v, "q")?,
            normal_quantity: optional_decimal(v, "nq")?,
            buyer_is_maker: v["m"].as_bool().ok_or("invalid maker direction")?,
            event_ms: integer(v, "E")?,
            transaction_ms: integer(v, "T")?,
        })
    }
    pub fn price_atoms(&self, scale: u8) -> Result<i64> {
        self.price
            .scaled(scale)
            .and_then(|n| i64::try_from(n).map_err(|_| "overflow".into()))
    }
    pub fn quantity_atoms(&self, scale: u8) -> Result<i64> {
        self.total_quantity
            .scaled(scale)
            .and_then(|n| i64::try_from(n).map_err(|_| "overflow".into()))
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ticker {
    pub update_id: u64,
    pub bid: Exact,
    pub bid_quantity: Exact,
    pub ask: Exact,
    pub ask_quantity: Exact,
    pub event_ms: u64,
    pub transaction_ms: u64,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    pub fn parse(raw: &[u8]) -> Result<Self> {
        let wrapper: serde_json::Value = serde_json::from_slice(raw).map_err(|e| e.to_string())?;
        let v = wrapper.get("data").unwrap_or(&wrapper);
        let event = v["e"].as_str().ok_or("missing mark price event")?;
        if event != "markPriceUpdate" {
            return Err("not a mark price update event".into());
        }
        let symbol = v["s"]
            .as_str()
            .ok_or("missing mark price symbol")?
            .to_owned();
        Ok(Self {
            symbol,
            price: decimal(v, "p")?,
            index: decimal(v, "i")?,
            estimated_settle: optional_decimal(v, "P")?,
            funding_rate: decimal(v, "r")?,
            moving_average: optional_decimal(v, "ap")?,
            event_ms: integer(v, "E")?,
            next_funding_ms: integer(v, "T")?,
        })
    }
    pub fn price_atoms(&self, scale: u8) -> Result<i64> {
        self.price
            .scaled(scale)
            .and_then(|n| i64::try_from(n).map_err(|_| "overflow".into()))
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum PublicEvent {
    Depth(DepthDelta),
    Trade(AggTrade),
    Ticker(Ticker),
    Mark(Mark),
}
fn integer(v: &Value, key: &str) -> Result<u64> {
    v[key].as_u64().ok_or(format!("missing/invalid {key}"))
}
fn decimal(v: &Value, key: &str) -> Result<Exact> {
    Exact::parse(v[key].as_str().ok_or(format!("missing/invalid {key}"))?)
}
fn optional_decimal(v: &Value, key: &str) -> Result<Option<Exact>> {
    v.get(key).map(|_| decimal(v, key)).transpose()
}
pub fn decode(raw: &[u8], symbol: &str, source: &str) -> Result<PublicEvent> {
    let wrapper: Value = serde_json::from_slice(raw).map_err(|e| e.to_string())?;
    let v = wrapper.get("data").unwrap_or(&wrapper);
    if v["s"].as_str() != Some(symbol) || v.get("st").is_some_and(|st| st.as_u64() != Some(1)) {
        return Err("unexpected public symbol/product type".into());
    }
    let event = v["e"].as_str().ok_or("missing public event type")?;
    if !matches!(
        (source, event),
        ("public", "depthUpdate" | "bookTicker") | ("market", "aggTrade" | "markPriceUpdate")
    ) {
        return Err("unsupported public event or source route".into());
    }
    match event {
        "depthUpdate" => Ok(PublicEvent::Depth(DepthDelta::parse(raw)?)),
        "aggTrade" => {
            let trade = AggTrade {
                symbol: v["s"]
                    .as_str()
                    .ok_or("missing aggregate trade symbol")?
                    .to_owned(),
                id: integer(v, "a")?,
                first_trade_id: integer(v, "f")?,
                last_trade_id: integer(v, "l")?,
                price: decimal(v, "p")?,
                total_quantity: decimal(v, "q")?,
                normal_quantity: optional_decimal(v, "nq")?,
                buyer_is_maker: v["m"].as_bool().ok_or("invalid maker direction")?,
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
            Ok(PublicEvent::Trade(trade))
        }
        "bookTicker" => {
            let ticker = Ticker {
                update_id: integer(v, "u")?,
                bid: decimal(v, "b")?,
                bid_quantity: decimal(v, "B")?,
                ask: decimal(v, "a")?,
                ask_quantity: decimal(v, "A")?,
                event_ms: integer(v, "E")?,
                transaction_ms: integer(v, "T")?,
            };
            if ticker.bid.atoms <= 0
                || ticker.ask.atoms <= 0
                || ticker.bid_quantity.atoms < 0
                || ticker.ask_quantity.atoms < 0
                || !ticker.bid.compare(ticker.ask)?.is_lt()
            {
                return Err("invalid bookTicker".into());
            }
            Ok(PublicEvent::Ticker(ticker))
        }
        "markPriceUpdate" => {
            let mark = Mark {
                symbol: symbol.to_owned(),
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
            Ok(PublicEvent::Mark(mark))
        }
        _ => Err("unsupported public event".into()),
    }
}
