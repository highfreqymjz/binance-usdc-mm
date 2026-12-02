//! Normalize public messages against the committed Core book and source cursors.
use crate::{Result, Venue, decimal, hash};
use mm_core::Units;
use mm_core::{
    engine::State,
    facts::{Coverage, Delta, Level, PublicTrade, Snapshot, Ticker},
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
    wrapper: Result<std::borrow::Cow<'a, Value>>,
}
impl<'a> PublicPacket<'a> {
    pub(crate) fn new(raw: &'a [u8]) -> Self {
        Self {
            raw,
            wrapper: serde_json::from_slice(raw)
                .map(std::borrow::Cow::Owned)
                .map_err(|_| "invalid public JSON".into()),
        }
    }

    pub(crate) fn from_parsed(raw: &'a [u8], wrapper: &'a Value) -> Self {
        Self { raw, wrapper: Ok(std::borrow::Cow::Borrowed(wrapper)) }
    }

    fn payload(&self) -> Result<&Value> {
        let wrapper = self.wrapper.as_ref().map_err(Clone::clone)?;
        Ok(wrapper.get("data").unwrap_or(wrapper.as_ref()))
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

#[derive(Clone)]
pub(crate) struct MarketAdapter {
    identity: Identity,
    units: Units,
    ingress_epoch: u64,
}
impl MarketAdapter {
    pub(crate) fn new(venue: Venue, identity: Identity, units: Units, state: &State) -> Result<Self> {
        identity.validate()?;
        crate::validate_symbol(&identity.instrument)?;
        if identity.venue != venue.name() {
            return Err("venue identity mismatch".into());
        }
        units.validate()?;
        let ingress_epoch = state
            .source_epochs
            .iter()
            .filter(|(source, _)| source.starts_with("public/") && source.as_str() != "public/transport")
            .map(|(_, epoch)| *epoch)
            .chain(state.public_sources.values().map(|cursor| cursor.epoch))
            .max()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or("public ingress epoch overflow")?;
        Ok(Self { identity, units, ingress_epoch })
    }

    /// Decode a late aggregate trade as reconstruction evidence only.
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
            price: trade.price_atoms(self.units.price_decimals)?,
            quantity: trade.quantity_atoms(self.units.quantity_decimals)?,
            normal_quantity: trade.normal_quantity_atoms(self.units.quantity_decimals)?,
            receive_ns,
            trade_ids: Some((trade.first_trade_id, trade.last_trade_id)),
        })
    }
    pub(crate) fn disconnect(&mut self) -> Result<()> {
        self.ingress_epoch = self.ingress_epoch.checked_add(1).ok_or("public ingress epoch overflow")?;
        Ok(())
    }

    pub(crate) fn decode_packet(
        &self,
        packet: &PublicPacket<'_>,
        observation: Result<PublicObservation>,
        receive_ns: u64,
        state: &State,
    ) -> Result<Option<Frame>> {
        // Reject an unrepresentable exchange clock before advancing book/cursors.
        let exchange_time_ns = observation
            .as_ref()
            .ok()
            .map(exchange_time_ns)
            .transpose()?
            .flatten();
        let mut facts = match packet
            .payload()
            .map_err(Reject::from)
            .and_then(|v| self.decode_facts(v, receive_ns, state, observation.as_ref().ok()))
        {
            Ok(facts) => facts,
            Err(Reject::Frame(e)) => return Err(e),
            Err(Reject::Book(e)) => vec![Fact::BookInvalid(e)],
        };
        let observation = match observation {
            Ok(observation) => Some(observation),
            Err(_) if facts.iter().any(|f| matches!(f, Fact::BookInvalid(_))) => None,
            Err(reason) => return Err(reason),
        };
        if facts.is_empty()
            && !observation.as_ref().is_some_and(|observation| {
                state.public_sources.get(PublicStream::DepthDelta.source())
                    .is_some_and(|cursor| cursor.bridges_snapshot(observation))
            })
        {
            return Ok(None);
        }
        let source = observation.as_ref().map_or("public/depth", |o| o.stream.source()).to_owned();
        let sequence = state
            .source_sequences
            .get(&source)
            .map_or(0, |(sequence, _)| *sequence)
            .checked_add(1)
            .ok_or("public source sequence overflow")?;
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
                    price: decimal(&r[0], self.units.price_decimals)?,
                    quantity: decimal(&r[1], self.units.quantity_decimals)?,
                })
            })
            .collect()
    }

    fn depth_levels(&self, levels: &[[String; 2]]) -> Result<Vec<Level>> {
        levels
            .iter()
            .map(|[p, q]| {
                Ok(Level {
                    price: mm_core::atoms(p, self.units.price_decimals)?,
                    quantity: mm_core::atoms(q, self.units.quantity_decimals)?,
                })
            })
            .collect()
    }
    fn snapshot(
        &self,
        book_epoch: u64,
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
            epoch: book_epoch.checked_add(1).ok_or("epoch overflow")?,
            sequence,
            receive_ns,
            bids,
            asks,
            coverage: Coverage {
                bid_floor,
                ask_ceiling,
            },
        };
        Ok(Fact::BookSnapshot(s))
    }
    fn is_reference_ticker(&self, payload: &Value) -> bool {
        self.identity.reference_market.as_ref().is_some_and(|reference| payload["s"].as_str() == Some(reference.symbol.as_str()))
            && matches!(payload["e"].as_str(), Some("bookTicker") | None)
            && payload["u"].is_u64()
    }

    fn decode_facts(
        &self,
        v: &Value,
        receive_ns: u64,
        state: &State,
        observation: Option<&PublicObservation>,
    ) -> std::result::Result<Vec<Fact>, Reject> {
        // Binance USDⓈ-M perpetual public streams.
        // Depth snapshot (REST) carries lastUpdateId/bids/asks.
        if let Some(seq) = v["lastUpdateId"].as_u64() {
            let bids = self.levels(&v["bids"])?;
            let asks = self.levels(&v["asks"])?;
            let fact = self.snapshot(state.book.epoch, seq, receive_ns, bids, asks)?;
            return Ok(vec![fact]);
        }
        // Depth update delta carries e=depthUpdate and U/u.
        if v.get("e").and_then(|v| v.as_str()) == Some("depthUpdate") {
            let d = crate::protocol::DepthDelta::from_payload(v)?;
            if d.s != self.identity.instrument {
                return Err("foreign Binance product".into());
            }
            let book = &state.book;
            let cursor = state.public_sources.get(PublicStream::DepthDelta.source())
                .filter(|cursor| cursor.epoch == self.ingress_epoch)
                .filter(|cursor| cursor.native_sequence == Some(book.sequence));
            let Some(cursor) = cursor.filter(|_| book.invalid.is_none()) else {
                return Err("Binance snapshot required".into());
            };
            let waiting_for_bridge = cursor.gap == Some(mm_core::input::PublicGap::SnapshotAwaitingBridge);
            if d.u < book.sequence || (!waiting_for_bridge && d.u == book.sequence) {
                return Ok(vec![]);
            }
            if waiting_for_bridge {
                if !observation.is_some_and(|observation| cursor.bridges_snapshot(observation)) {
                    return Err("Binance snapshot bridge missing".into());
                }
                if d.u == book.sequence {
                    return Ok(vec![]);
                }
            } else if d.pu != book.sequence {
                return Err("Binance depth parent gap".into());
            }
            let delta = Delta {
                epoch: book.epoch,
                parent_sequence: book.sequence,
                sequence: d.u,
                receive_ns,
                bids: self.depth_levels(&d.b)?,
                asks: self.depth_levels(&d.a)?,
            };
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
            let scale = self.units.price_decimals;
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
                bid: frame(decimal(&v["b"], self.units.price_decimals))?,
                bid_quantity: frame(decimal(&v["B"], self.units.quantity_decimals))?,
                ask: frame(decimal(&v["a"], self.units.price_decimals))?,
                ask_quantity: frame(decimal(&v["A"], self.units.quantity_decimals))?,
                receive_ns,
            };
            return Ok(vec![Fact::Ticker(ticker)]);
        }
        Err(Reject::Frame("unsupported Binance public event".into()))
    }
}
