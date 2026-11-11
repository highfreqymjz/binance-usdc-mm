//! Venue sequence validation precedes canonical facts. A reconnect requires a new snapshot.
use crate::{Result, Venue, decimal, hash};
use mm_core::{
    facts::{Book, Coverage, Delta, Level, PublicTrade, Snapshot, Ticker},
    input::{Fact, Frame},
    joint::controller::Identity,
};
use serde_json::Value;
use trading_types::Units;
/// Why a public frame was refused. Only `Book` invalidates the order book;
/// `Frame` is a malformed non-book message that is reported and dropped.
enum Reject {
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
/// Mark and index prices are published with more digits than the price grid.
/// Round half-up to the nearest price atom; they are never order prices.
fn nearest_price(v: &Value, scale: u8) -> Result<i64> {
    let text = match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => return Err("missing reference decimal".into()),
    };
    let wide = trading_types::wide_atoms(&text, 18)?;
    let unit = 10i128.pow(u32::from(18 - scale.min(18)));
    if wide <= 0 {
        return Err("non-positive reference price".into());
    }
    let atoms = wide.checked_add(unit / 2).ok_or("reference overflow")? / unit;
    i64::try_from(atoms).map_err(|_| "reference overflow".into())
}
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct MarketAdapter {
    venue: Venue,
    identity: Identity,
    book: Book,
    first_binance: bool,
    frame_sequence: u64,
}
impl MarketAdapter {
    pub fn new(
        venue: Venue,
        identity: Identity,
        units: Units,
        maximum_levels: usize,
    ) -> Result<Self> {
        identity.validate()?;
        crate::validate_symbol(&identity.instrument)?;
        if identity.venue != venue.name() {
            return Err("venue identity mismatch".into());
        }
        Ok(Self {
            venue,
            identity,
            book: Book::new(units, maximum_levels)?,
            first_binance: false,
            frame_sequence: 0,
        })
    }
    pub fn book(&self) -> &Book {
        &self.book
    }

    pub fn identity(&self) -> &Identity {
        &self.identity
    }
    pub fn disconnect(&mut self) {
        self.book.invalid = Some("connection_lost_snapshot_required".into());
    }
    pub fn seed_sequence(&mut self, sequence: u64, epoch: u64) {
        self.frame_sequence = sequence;
        self.book.epoch = epoch;
        self.disconnect();
    }
    /// The production decoder borrows the one committed book for protocol
    /// validation. Only the candidate owns a temporary copy; no depth survives
    /// inside the session parser after normalization.
    pub fn decode_canonical(
        &mut self,
        raw: &[u8],
        receive_ns: u64,
        canonical: &Book,
    ) -> Result<Option<Frame>> {
        self.book = canonical.clone();
        let result = self.decode(raw, receive_ns);
        self.book.bids.clear();
        self.book.asks.clear();
        self.book.coverage = None;
        result
    }
    /// `Ok(None)`: nothing to commit. `Err`: a malformed non-book frame; the
    /// book is untouched. Book protocol violations become `BookInvalid` facts.
    pub fn decode(&mut self, raw: &[u8], receive_ns: u64) -> Result<Option<Frame>> {
        let facts = match self.decode_facts(raw, receive_ns) {
            Ok(facts) if facts.is_empty() => return Ok(None),
            Ok(facts) => facts,
            Err(Reject::Frame(e)) => return Err(e),
            Err(Reject::Book(e)) => {
                self.book.invalid = Some(e.clone());
                vec![Fact::BookInvalid(e)]
            }
        };
        self.frame_sequence = self
            .frame_sequence
            .checked_add(1)
            .ok_or("frame sequence overflow")?;
        Ok(Some(Frame {
            run_id: self.identity.instrument.clone(),
            identity: self.identity.clone(),
            source: "public_book".into(),
            sequence: self.frame_sequence,
            receive_ns,
            wall_time_ns: receive_ns,
            exchange_time_ns: None,
            evidence_hash: hash(raw),
            facts,
            delivered: None,
            continuous: None,
        }))
    }
    /// Mark plus the independent index. A missing index stays missing; mark is
    /// never its fallback.
    fn reference(&self, mark: &Value, index: &Value, receive_ns: u64) -> Result<Vec<Fact>> {
        let scale = self.book.units.price_decimals;
        let mut facts = vec![Fact::OfficialMark(mm_core::facts::OfficialMark {
            price_atoms: nearest_price(mark, scale)?,
            receive_ns,
        })];
        if !index.is_null() {
            facts.push(Fact::ReferencePrice(mm_core::facts::OfficialMark {
                price_atoms: nearest_price(index, scale)?,
                receive_ns,
            }));
        }
        Ok(facts)
    }
    /// Kraken futures feeds other than the book: `ticker`, `trade`,
    /// `trade_snapshot`. None of them carries book sequence state.
    fn kraken_auxiliary(
        &self,
        v: &Value,
        receive_ns: u64,
    ) -> std::result::Result<Vec<Fact>, Reject> {
        let feed = v["feed"].as_str().unwrap_or_default();
        if !matches!(feed, "ticker" | "trade" | "trade_snapshot") {
            // Feeds this adapter never subscribed to carry no evidence it uses.
            return Ok(vec![]);
        }
        if v["product_id"].as_str() != Some(&self.identity.instrument) {
            return Err("foreign Kraken product".into());
        }
        match feed {
            "ticker" => frame(self.reference(&v["markPrice"], &v["index"], receive_ns)),
            // Only ordinary matches are prints of the visible book; liquidation,
            // termination and block trades are not, and the snapshot is history.
            "trade" if v["type"] == "fill" => {
                let side = match v["side"].as_str() {
                    Some("buy") => 1,
                    Some("sell") => -1,
                    _ => return Err(Reject::Frame("invalid Kraken trade side".into())),
                };
                // `seq` numbers the messages of one subscription and may restart
                // lower on a new connection, while trade ids must rise for the
                // life of the engine. Order by venue time, then by `seq` within
                // one millisecond.
                let seq = v["seq"]
                    .as_u64()
                    .ok_or_else(|| Reject::Frame("missing Kraken trade sequence".into()))?;
                let trade_id = v["time"]
                    .as_u64()
                    .and_then(|ms| ms.checked_mul(1 << 20))
                    .and_then(|id| id.checked_add(seq & 0xF_FFFF))
                    .ok_or_else(|| Reject::Frame("invalid Kraken trade time".into()))?;
                Ok(vec![Fact::PublicTrade(PublicTrade {
                    trade_id,
                    side,
                    price: frame(decimal(&v["price"], self.book.units.price_decimals))?,
                    quantity: frame(decimal(&v["qty"], self.book.units.quantity_decimals))?,
                    receive_ns,
                })])
            }
            _ => Ok(vec![]),
        }
    }
    fn levels(&self, v: &Value, objects: bool) -> Result<Vec<Level>> {
        v.as_array()
            .ok_or("missing book levels")?
            .iter()
            .map(|r| {
                let (p, q) = if objects {
                    (&r["price"], &r["qty"])
                } else {
                    (&r[0], &r[1])
                };
                Ok(Level {
                    price: decimal(p, self.book.units.price_decimals)?,
                    quantity: decimal(q, self.book.units.quantity_decimals)?,
                })
            })
            .collect()
    }
    fn snapshot(
        &mut self,
        sequence: u64,
        receive_ns: u64,
        bids: Vec<Level>,
        asks: Vec<Level>,
    ) -> Result<Fact> {
        // The snapshot is known depth down to its deepest bid and up to its
        // deepest ask, as the book recomputes after every delta. Its best
        // prices are not the bound: a first delta that removes the best bid
        // or ask must not invalidate the book.
        let bid_floor = bids.iter().map(|l| l.price).min().ok_or("empty bids")?;
        let ask_ceiling = asks.iter().map(|l| l.price).max().ok_or("empty asks")?;
        let s = Snapshot {
            epoch: self.book.epoch.checked_add(1).ok_or("epoch overflow")?,
            sequence,
            receive_ns,
            bids,
            asks,
            coverage: Coverage {
                bid_floor,
                ask_ceiling,
            },
        };
        self.book.snapshot(&s)?;
        Ok(Fact::BookSnapshot(s))
    }
    fn decode_facts(
        &mut self,
        raw: &[u8],
        receive_ns: u64,
    ) -> std::result::Result<Vec<Fact>, Reject> {
        let wrapper: Value = serde_json::from_slice(raw).map_err(|_| "invalid public JSON")?;
        let v = wrapper.get("data").unwrap_or(&wrapper);
        if self.venue == Venue::Kraken {
            if v.get("event").is_some() {
                if matches!(v["event"].as_str(), Some("error" | "subscribed_failed")) {
                    return Err("Kraken subscription rejected".into());
                }
                return Ok(vec![]);
            }
            if v["feed"] == "heartbeat" {
                return Ok(vec![]);
            }
            if !matches!(v["feed"].as_str(), Some("book" | "book_snapshot")) {
                return self.kraken_auxiliary(v, receive_ns);
            }
            if v["product_id"].as_str() != Some(&self.identity.instrument) {
                return Err("foreign Kraken product".into());
            }
            let seq = v["seq"].as_u64().ok_or("missing Kraken book sequence")?;
            if v["feed"] == "book_snapshot" {
                let bids = self.levels(&v["bids"], true)?;
                let asks = self.levels(&v["asks"], true)?;
                return Ok(vec![self.snapshot(seq, receive_ns, bids, asks)?]);
            }
            if self.book.invalid.is_some() || self.book.sequence.checked_add(1) != Some(seq) {
                return Err("Kraken book sequence gap; resubscribe".into());
            }
            let l = Level {
                price: decimal(&v["price"], self.book.units.price_decimals)?,
                quantity: decimal(&v["qty"], self.book.units.quantity_decimals)?,
            };
            let (bids, asks) = match v["side"].as_str() {
                Some("buy") => (vec![l], vec![]),
                Some("sell") => (vec![], vec![l]),
                _ => return Err("invalid Kraken book side".into()),
            };
            let d = Delta {
                epoch: self.book.epoch,
                parent_sequence: self.book.sequence,
                sequence: seq,
                receive_ns,
                bids,
                asks,
            };
            self.book.delta(&d)?;
            Ok(vec![Fact::BookDelta(d)])
        } else {
            // Binance USDC perpetual public streams.
            // Depth snapshot (REST) carries lastUpdateId/bids/asks.
            if let Some(seq) = v["lastUpdateId"].as_u64() {
                let bids = self.levels(&v["bids"], false)?;
                let asks = self.levels(&v["asks"], false)?;
                let fact = self.snapshot(seq, receive_ns, bids, asks)?;
                self.first_binance = true;
                return Ok(vec![fact]);
            }
            // Depth update delta carries e=depthUpdate and U/u.
            if v.get("e").and_then(|v| v.as_str()) == Some("depthUpdate") {
                let d = binance_protocol::DepthDelta::parse(raw)?;
                if d.s != self.identity.instrument {
                    return Err("foreign Binance product".into());
                }
                if self.book.invalid.is_some() {
                    return Err("Binance snapshot required".into());
                }
                if d.u < self.book.sequence || (!self.first_binance && d.u == self.book.sequence) {
                    return Ok(vec![]);
                }
                if self.first_binance {
                    if d.first > self.book.sequence || d.u < self.book.sequence {
                        return Err("Binance snapshot bridge missing".into());
                    }
                    self.first_binance = false;
                    if d.u == self.book.sequence {
                        return Ok(vec![]);
                    }
                } else if d.pu != self.book.sequence {
                    return Err("Binance depth parent gap".into());
                }
                let delta = Delta {
                    epoch: self.book.epoch,
                    parent_sequence: self.book.sequence,
                    sequence: d.u,
                    receive_ns,
                    bids: self.levels(&v["b"], false)?,
                    asks: self.levels(&v["a"], false)?,
                };
                self.book.delta(&delta)?;
                return Ok(vec![Fact::BookDelta(delta)]);
            }
            // Everything below is a non-book stream: a malformed frame is
            // reported without invalidating the book. A foreign symbol still
            // invalidates it, because the connection itself is then suspect.
            // Aggregated trade: e=aggTrade. Not latent order counts; one observed print.
            let event = v.get("e").and_then(|v| v.as_str());
            if event == Some("aggTrade") {
                let trade = frame(binance_protocol::AggTrade::parse(raw))?;
                if trade.symbol != self.identity.instrument {
                    return Err("foreign Binance aggregate trade".into());
                }
                let t = PublicTrade {
                    trade_id: trade.id,
                    side: if trade.buyer_is_maker { -1 } else { 1 },
                    price: frame(trade.price_atoms(self.book.units.price_decimals))?,
                    quantity: frame(trade.quantity_atoms(self.book.units.quantity_decimals))?,
                    receive_ns,
                };
                return Ok(vec![Fact::PublicTrade(t)]);
            }
            // Mark price update: e=markPriceUpdate. T is next funding time, not a trade clock.
            if event == Some("markPriceUpdate") {
                let mark = frame(binance_protocol::Mark::parse(raw))?;
                if mark.symbol != self.identity.instrument {
                    return Err("foreign Binance mark price".into());
                }
                return frame(self.reference(&v["p"], &v["i"], receive_ns));
            }
            // Book ticker: u, s, b, B, a, A. Best bid/ask touch.
            let is_book_ticker = v.get("u").is_some_and(|v| v.is_u64())
                && v.get("s").is_some_and(|v| v.as_str().is_some());
            if is_book_ticker {
                if v["s"].as_str() != Some(&self.identity.instrument) {
                    return Err("foreign Binance book ticker".into());
                }
                let ticker = Ticker {
                    bid: frame(decimal(&v["b"], self.book.units.price_decimals))?,
                    bid_quantity: frame(decimal(&v["B"], self.book.units.quantity_decimals))?,
                    ask: frame(decimal(&v["a"], self.book.units.price_decimals))?,
                    ask_quantity: frame(decimal(&v["A"], self.book.units.quantity_decimals))?,
                    receive_ns,
                };
                return Ok(vec![Fact::Ticker(ticker)]);
            }
            Err(Reject::Frame("unsupported Binance public event".into()))
        }
    }
}
