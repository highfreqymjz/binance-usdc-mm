//! Venue sequence validation precedes canonical facts. A reconnect requires a new snapshot.
use crate::protocol::market::{Content, PublicFrame, Reject};
use crate::{Result, Venue};
use mm_core::Units;
use mm_core::{
    facts::{Book, Coverage, Delta, Level, Snapshot},
    input::{Fact, Frame, PublicObservation, PublicStream},
    joint::controller::Identity,
};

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

    /// The frame the kernel commits for one decoded public frame, checked
    /// against the kernel's book. `content` and `raw_sha256` are the
    /// frame's; `observation` is its `MarketAdapter::observation`.
    pub(crate) fn canonical_frame(
        &mut self,
        content: std::result::Result<Content, Reject>,
        raw_sha256: &str,
        observation: Result<PublicObservation>,
        receive_ns: u64,
        canonical: &Book,
    ) -> Result<Option<Frame>> {
        self.book = canonical.clone();
        let result = self.frame(content, raw_sha256, observation, receive_ns);
        self.book.bids.clear();
        self.book.asks.clear();
        self.book.coverage = None;
        result
    }
    /// `Ok(None)`: nothing to commit. `Err`: a malformed non-book frame; the
    /// book is untouched. Book protocol violations become `BookInvalid` facts.
    fn frame(
        &mut self,
        content: std::result::Result<Content, Reject>,
        raw_sha256: &str,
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
        let mut facts = match content.and_then(|content| self.facts(content, receive_ns)) {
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
            .map_or_else(|| raw_sha256.to_owned(), |o| o.raw_sha256.clone());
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
    /// The source identity of a decoded frame under this ingress epoch.
    pub(crate) fn observation(&self, frame: &PublicFrame) -> Result<PublicObservation> {
        let source = frame.source.as_ref().map_err(Clone::clone)?;
        let id = source.native_sequence;
        Ok(PublicObservation {
            stream: source.stream,
            epoch: self.ingress_epoch,
            connection: None,
            sampled_receive_ns: None,
            environment: None,
            historical: false,
            event_id: match source.stream {
                PublicStream::DepthSnapshot => format!("snapshot:{}:{id}", self.ingress_epoch),
                PublicStream::DepthDelta => format!("delta:{id}"),
                PublicStream::AggregateTrade => format!("trade:{id}"),
                PublicStream::Mark => format!("mark:{id}"),
                PublicStream::BookTicker | PublicStream::ReferenceBookTicker => {
                    format!("ticker:{id}")
                }
            },
            native_sequence: Some(id),
            native_parent: source.native_parent,
            first_sequence: source.first_sequence,
            event_ms: source.event_ms,
            transaction_ms: source.transaction_ms,
            payload_sha256: source.payload_sha256.clone(),
            raw_sha256: frame.raw_sha256.clone(),
        })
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
    /// The facts of `content` against the book: the snapshot bridge and
    /// the depth sequence are checked here, and the book advanced.
    fn facts(
        &mut self,
        content: Content,
        receive_ns: u64,
    ) -> std::result::Result<Vec<Fact>, Reject> {
        match content {
            Content::Snapshot { sequence, levels } => {
                let (bids, asks) = levels?;
                let fact = self.snapshot(sequence, receive_ns, bids, asks)?;
                self.first_binance = true;
                Ok(vec![fact])
            }
            Content::Depth { first, last, parent, bids, asks } => {
                if self.book.invalid.is_some() {
                    return Err("Binance snapshot required".into());
                }
                if last < self.book.sequence || (!self.first_binance && last == self.book.sequence) {
                    return Ok(vec![]);
                }
                if self.first_binance {
                    if first > self.book.sequence || last < self.book.sequence {
                        return Err("Binance snapshot bridge missing".into());
                    }
                    self.first_binance = false;
                    if last == self.book.sequence {
                        return Ok(vec![]);
                    }
                } else if parent != self.book.sequence {
                    return Err("Binance depth parent gap".into());
                }
                let delta = Delta {
                    epoch: self.book.epoch,
                    parent_sequence: self.book.sequence,
                    sequence: last,
                    receive_ns,
                    bids: bids?,
                    asks: asks?,
                };
                self.book.delta(&delta)?;
                Ok(vec![Fact::BookDelta(delta)])
            }
            Content::Trade(trade) => Ok(vec![Fact::PublicTrade(trade)]),
            Content::Facts(facts) => Ok(facts),
        }
    }
}
