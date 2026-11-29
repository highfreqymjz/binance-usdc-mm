//! Venue sequence validation precedes canonical facts. A reconnect requires a new snapshot.
use crate::{Result, Venue, decimal, hash};
use mm_core::Units;
use mm_core::{
    facts::{Book, Coverage, Delta, Level, PublicTrade, Snapshot, Ticker},
    input::{Fact, Frame, PublicObservation, PublicStream},
    joint::controller::Identity,
};
use serde_json::Value;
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
fn nearest_price(price: crate::protocol::market::Exact, scale: u8) -> Result<i64> {
    let wide = price.scaled(18)?;
    let unit = 10i128.pow(u32::from(18 - scale.min(18)));
    if wide <= 0 {
        return Err("non-positive reference price".into());
    }
    let atoms = wide.checked_add(unit / 2).ok_or("reference overflow")? / unit;
    i64::try_from(atoms).map_err(|_| "reference overflow".into())
}
/// Keep the wire bytes and the parsed JSON together so exchange identity,
/// depth normalization and historical backfill all read the same payload.
pub(crate) struct PublicPacket<'a> {
    raw: &'a [u8],
    wrapper: Result<Value>,
}
impl<'a> PublicPacket<'a> {
    pub(crate) fn new(raw: &'a [u8]) -> Self {
        Self {
            raw,
            wrapper: serde_json::from_slice(raw).map_err(|_| "invalid public JSON".into()),
        }
    }

    fn payload(&self) -> Result<&Value> {
        let wrapper = self.wrapper.as_ref().map_err(Clone::clone)?;
        Ok(wrapper.get("data").unwrap_or(wrapper))
    }
}

pub(crate) fn exchange_time_ns(observation: &PublicObservation) -> Result<Option<u64>> {
    observation
        .transaction_ms
        .or(observation.event_ms)
        .map(|ms| {
            ms.checked_mul(1_000_000)
                .ok_or_else(|| "exchange timestamp overflow".into())
        })
        .transpose()
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct MarketAdapter {
    venue: Venue,
    identity: Identity,
    book: Book,
    first_binance: bool,
    source_sequences: std::collections::BTreeMap<String, u64>,
    ingress_epoch: u64,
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
            source_sequences: std::collections::BTreeMap::new(),
            ingress_epoch: 1,
        })
    }
    pub fn book(&self) -> &Book {
        &self.book
    }

    pub fn identity(&self) -> &Identity {
        &self.identity
    }

    /// Decode a late aggregate trade without mutating the adapter's live book
    /// or current-market cursors. The fact is reconstruction evidence only.
    pub(crate) fn decode_historical_trade(
        &self,
        packet: &PublicPacket<'_>,
        receive_ns: u64,
    ) -> Result<Fact> {
        Ok(Fact::HistoricalPublicTrade(
            self.trade(packet.payload()?, receive_ns)?,
        ))
    }

    fn trade(&self, payload: &Value, receive_ns: u64) -> Result<PublicTrade> {
        let trade = crate::protocol::AggTrade::from_payload(payload)?;
        if trade.symbol != self.identity.instrument {
            return Err("foreign Binance aggregate trade".into());
        }
        Ok(PublicTrade {
            trade_id: trade.id,
            side: if trade.buyer_is_maker { -1 } else { 1 },
            price: trade.price_atoms(self.book.units.price_decimals)?,
            quantity: trade.quantity_atoms(self.book.units.quantity_decimals)?,
            normal_quantity: trade.normal_quantity_atoms(self.book.units.quantity_decimals)?,
            receive_ns,
            trade_ids: Some((trade.first_trade_id, trade.last_trade_id)),
        })
    }
    pub fn disconnect(&mut self) -> Result<()> {
        self.book.invalid = Some("connection_lost_snapshot_required".into());
        self.ingress_epoch = self
            .ingress_epoch
            .checked_add(1)
            .ok_or("public ingress epoch overflow")?;
        Ok(())
    }
    pub fn seed_sources(&mut self, state: &mm_core::engine::State) -> Result<()> {
        self.book.epoch = state.book.epoch;
        self.book.invalid = Some("connection_lost_snapshot_required".into());
        for (source, (sequence, _)) in &state.source_sequences {
            if source.starts_with("public/") {
                self.source_sequences.insert(source.clone(), *sequence);
            }
        }
        let next = state
            .public_sources
            .values()
            .map(|s| s.epoch)
            .max()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or("public ingress epoch overflow")?;
        self.ingress_epoch = self.ingress_epoch.max(next);
        Ok(())
    }
    pub fn sync_sequences(&mut self, state: &mm_core::engine::State) {
        for (source, (sequence, _)) in &state.source_sequences {
            if source.starts_with("public/") {
                self.source_sequences.insert(source.clone(), *sequence);
            }
        }
    }

    pub(crate) fn decode_canonical_packet(
        &mut self,
        packet: &PublicPacket<'_>,
        observation: Result<PublicObservation>,
        receive_ns: u64,
        canonical: &Book,
    ) -> Result<Option<Frame>> {
        self.book = canonical.clone();
        let result = self.decode_packet(packet, observation, receive_ns);
        self.book.bids.clear();
        self.book.asks.clear();
        self.book.coverage = None;
        result
    }
    /// `Ok(None)`: nothing to commit. `Err`: a malformed non-book frame; the
    /// book is untouched. Book protocol violations become `BookInvalid` facts.
    pub fn decode(&mut self, raw: &[u8], receive_ns: u64) -> Result<Option<Frame>> {
        let packet = PublicPacket::new(raw);
        let observation = self.observation(&packet);
        self.decode_packet(&packet, observation, receive_ns)
    }

    fn decode_packet(
        &mut self,
        packet: &PublicPacket<'_>,
        observation: Result<PublicObservation>,
        receive_ns: u64,
    ) -> Result<Option<Frame>> {
        // Reject an unrepresentable exchange clock before advancing book/cursors.
        let exchange_time_ns = observation
            .as_ref()
            .ok()
            .map(exchange_time_ns)
            .transpose()?
            .flatten();
        let waiting_for_bridge = self.first_binance;
        let mut facts = match packet
            .payload()
            .map_err(Reject::from)
            .and_then(|v| self.decode_facts(v, receive_ns))
        {
            Ok(facts) => facts,
            Err(Reject::Frame(e)) => return Err(e),
            Err(Reject::Book(e)) => {
                self.book.invalid = Some(e.clone());
                vec![Fact::BookInvalid(e)]
            }
        };
        let observation = match observation {
            Ok(observation) => Some(observation),
            Err(_) if facts.iter().any(|f| matches!(f, Fact::BookInvalid(_))) => None,
            Err(reason) => return Err(reason),
        };
        if facts.is_empty()
            && !(waiting_for_bridge
                && !self.first_binance
                && observation
                    .as_ref()
                    .is_some_and(|o| o.stream == PublicStream::DepthDelta))
        {
            return Ok(None);
        }
        let source = observation
            .as_ref()
            .map_or("public/depth", |o| o.stream.source())
            .to_string();
        let sequence = self
            .source_sequences
            .get(&source)
            .copied()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or("public source sequence overflow")?;
        self.source_sequences.insert(source.clone(), sequence);
        let evidence_hash = observation
            .as_ref()
            .map_or_else(|| hash(packet.raw), |o| o.raw_sha256.clone());
        if let Some(observation) = observation {
            facts.push(Fact::PublicObservation(observation));
        }
        Ok(Some(Frame {
            epoch: self.ingress_epoch,
            run_id: format!("{}:public:{}", self.identity.instrument, self.ingress_epoch),
            identity: self.identity.clone(),
            source,
            sequence,
            receive_ns,
            wall_time_ns: 0,
            exchange_time_ns,
            evidence_hash,
            facts,
        }))
    }
    pub(crate) fn observation(&self, packet: &PublicPacket<'_>) -> Result<PublicObservation> {
        let v = packet.payload()?;
        let reference = self.is_reference_ticker(v);
        if !reference && v["s"]
            .as_str()
            .is_some_and(|s| s != self.identity.instrument)
        {
            return Err("foreign public source symbol".into());
        }
        let (stream, native_sequence, parent, first, event_id) =
            if let Some(id) = v["lastUpdateId"].as_u64() {
                (
                    PublicStream::DepthSnapshot,
                    Some(id),
                    None,
                    None,
                    format!("snapshot:{}:{id}", self.ingress_epoch),
                )
            } else {
                match v["e"].as_str() {
                    Some("depthUpdate") => {
                        let id = v["u"].as_u64().ok_or("missing final depth sequence")?;
                        (
                            PublicStream::DepthDelta,
                            Some(id),
                            v["pu"].as_u64(),
                            v["U"].as_u64(),
                            format!("delta:{id}"),
                        )
                    }
                    Some("aggTrade") => {
                        let id = v["a"].as_u64().ok_or("missing aggregate trade identity")?;
                        (
                            PublicStream::AggregateTrade,
                            Some(id),
                            None,
                            None,
                            format!("trade:{id}"),
                        )
                    }
                    Some("markPriceUpdate") => {
                        let id = v["E"].as_u64().ok_or("missing mark event time")?;
                        (
                            PublicStream::Mark,
                            Some(id),
                            None,
                            None,
                            format!("mark:{id}"),
                        )
                    }
                    Some("bookTicker") | None if v["u"].is_u64() => {
                        let id = v["u"].as_u64().ok_or("missing ticker update identity")?;
                        (
                            if reference { PublicStream::ReferenceBookTicker } else { PublicStream::BookTicker },
                            Some(id),
                            None,
                            None,
                            format!("ticker:{id}"),
                        )
                    }
                    _ => return Err("unsupported public observation".into()),
                }
            };
        Ok(PublicObservation {
            stream,
            epoch: self.ingress_epoch,
            connection: None,
            sampled_receive_ns: None,
            environment: None,
            historical: false,
            event_id,
            native_sequence,
            native_parent: parent,
            first_sequence: first,
            event_ms: v["E"].as_u64(),
            transaction_ms: if stream == PublicStream::Mark {
                None
            } else {
                v["T"].as_u64()
            },
            payload_sha256: hash(&serde_json::to_vec(v).map_err(|e| e.to_string())?),
            raw_sha256: hash(packet.raw),
        })
    }
    fn levels(&self, v: &Value) -> Result<Vec<Level>> {
        v.as_array()
            .ok_or("missing book levels")?
            .iter()
            .map(|r| {
                Ok(Level {
                    price: decimal(&r[0], self.book.units.price_decimals)?,
                    quantity: decimal(&r[1], self.book.units.quantity_decimals)?,
                })
            })
            .collect()
    }

    fn depth_levels(&self, levels: &[[String; 2]]) -> Result<Vec<Level>> {
        levels
            .iter()
            .map(|[p, q]| {
                Ok(Level {
                    price: mm_core::atoms(p, self.book.units.price_decimals)?,
                    quantity: mm_core::atoms(q, self.book.units.quantity_decimals)?,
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
    fn is_reference_ticker(&self, payload: &Value) -> bool {
        self.identity.reference_market.as_ref().is_some_and(|reference| payload["s"].as_str() == Some(reference.symbol.as_str()))
            && matches!(payload["e"].as_str(), Some("bookTicker") | None)
            && payload["u"].is_u64()
    }

    fn decode_facts(
        &mut self,
        v: &Value,
        receive_ns: u64,
    ) -> std::result::Result<Vec<Fact>, Reject> {
        // Binance USDⓈ-M perpetual public streams.
        // Depth snapshot (REST) carries lastUpdateId/bids/asks.
        if let Some(seq) = v["lastUpdateId"].as_u64() {
            let bids = self.levels(&v["bids"])?;
            let asks = self.levels(&v["asks"])?;
            let fact = self.snapshot(seq, receive_ns, bids, asks)?;
            self.first_binance = true;
            return Ok(vec![fact]);
        }
        // Depth update delta carries e=depthUpdate and U/u.
        if v.get("e").and_then(|v| v.as_str()) == Some("depthUpdate") {
            let d = crate::protocol::DepthDelta::from_payload(v)?;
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
                bids: self.depth_levels(&d.b)?,
                asks: self.depth_levels(&d.a)?,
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
            if v["s"]
                .as_str()
                .is_some_and(|s| s != self.identity.instrument)
            {
                return Err("foreign Binance aggregate trade".into());
            }
            return Ok(vec![Fact::PublicTrade(frame(self.trade(v, receive_ns))?)]);
        }
        // Mark price update: e=markPriceUpdate. T is next funding time, not a trade clock.
        if event == Some("markPriceUpdate") {
            let mark = frame(crate::protocol::Mark::from_payload(v))?;
            if mark.symbol != self.identity.instrument {
                return Err("foreign Binance mark price".into());
            }
            let scale = self.book.units.price_decimals;
            return Ok(vec![
                Fact::OfficialMark(mm_core::facts::OfficialMark {
                    price_atoms: frame(nearest_price(mark.price, scale))?,
                    receive_ns,
                }),
                Fact::ReferencePrice(mm_core::facts::OfficialMark {
                    price_atoms: frame(nearest_price(mark.index, scale))?,
                    receive_ns,
                }),
                Fact::FundingForecast(mm_core::facts::FundingForecast {
                    rate_atoms: mark.funding_rate.atoms,
                    rate_scale: mark.funding_rate.scale,
                    next_funding_ms: mark.next_funding_ms,
                    event_ms: mark.event_ms,
                    receive_ns,
                }),
            ]);
        }
        // Book ticker: u, s, b, B, a, A. Best bid/ask touch.
        let is_book_ticker = v.get("u").is_some_and(|v| v.is_u64())
            && v.get("s").is_some_and(|v| v.as_str().is_some());
        if is_book_ticker {
            if let Some(reference) = self.identity.reference_market.as_ref().filter(|_| self.is_reference_ticker(v)) {
                // Reference atoms use the reference instrument grid. They never
                // enter the order book, quantity grid or execution ledger.
                let ticker = Ticker {
                    bid: frame(decimal(&v["b"], reference.units.price_decimals))?,
                    bid_quantity: frame(decimal(&v["B"], reference.units.quantity_decimals))?,
                    ask: frame(decimal(&v["a"], reference.units.price_decimals))?,
                    ask_quantity: frame(decimal(&v["A"], reference.units.quantity_decimals))?,
                    receive_ns,
                };
                return Ok(vec![Fact::ReferenceTicker(ticker)]);
            }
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
