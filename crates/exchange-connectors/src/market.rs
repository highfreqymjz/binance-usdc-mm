//! Venue sequence validation precedes canonical facts. A reconnect requires a new snapshot.
//!
//! The adapter holds no book. The snapshot bridge and the depth sequence are
//! judged against the kernel's book by sequence alone; the book itself is
//! updated once per event, by the kernel, when the frame is committed.
use crate::protocol::market::{Content, Event, Reject};
use crate::{Result, Venue};
use mm_core::{
    engine::State,
    facts::{Book, Coverage, Delta, Snapshot},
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

#[derive(Clone)]
pub struct MarketAdapter {
    identity: Identity,
    /// A snapshot was committed and the depth update that bridges it has
    /// not been seen yet.
    awaiting_bridge: bool,
    ingress_epoch: u64,
    /// Public events dropped as redeliveries by their native sequence, per
    /// stream (`PublicCursor::duplicate`): runtime evidence of the protocol
    /// reading that every stream's sequence only grows.
    redeliveries: std::collections::BTreeMap<mm_core::input::PublicStream, Redeliveries>,
}
/// Redeliveries dropped on one public stream.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct Redeliveries {
    pub dropped: u64,
    /// Of `dropped`, those on the same ingress epoch as the stream's last
    /// accepted event: no reconnect replays them, so under the protocol
    /// reading this stays 0 (a resent book ticker `u`, two marks of one
    /// event time, a gateway clock behind the last mark).
    pub within_connection: u64,
}
impl MarketAdapter {
    /// The adapter of a session that starts after `state`: its ingress epoch
    /// follows every public epoch the journal holds.
    pub fn new(venue: Venue, identity: Identity, state: &State) -> Result<Self> {
        identity.validate()?;
        crate::validate_symbol(&identity.instrument)?;
        if identity.venue != venue.name() {
            return Err("venue identity mismatch".into());
        }
        let ingress_epoch = state
            .public_sources
            .values()
            .map(|s| s.epoch)
            .max()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or("public ingress epoch overflow")?;
        Ok(Self {
            identity,
            awaiting_bridge: false,
            ingress_epoch,
            redeliveries: std::collections::BTreeMap::new(),
        })
    }
    /// Counts one redelivery `observation` dropped against `cursor`.
    pub(crate) fn count_redelivery(&mut self, observation: &PublicObservation, cursor: &mm_core::input::PublicCursor) {
        let count = self.redeliveries.entry(observation.stream).or_default();
        count.dropped = count.dropped.saturating_add(1);
        if observation.epoch == cursor.epoch {
            count.within_connection = count.within_connection.saturating_add(1);
        }
    }
    pub fn redeliveries(&self) -> &std::collections::BTreeMap<mm_core::input::PublicStream, Redeliveries> {
        &self.redeliveries
    }
    pub fn disconnect(&mut self) -> Result<()> {
        self.ingress_epoch = self
            .ingress_epoch
            .checked_add(1)
            .ok_or("public ingress epoch overflow")?;
        Ok(())
    }
    /// What `canonical_frame` returned with a frame, once the kernel has
    /// accepted that frame (or there was none to commit).
    pub(crate) fn set_awaiting_bridge(&mut self, awaiting: bool) {
        self.awaiting_bridge = awaiting;
    }
    /// The source identity of a decoded event under this ingress epoch.
    pub(crate) fn observation(
        &self,
        event: &Event,
        evidence_sha256: &str,
        connection: Option<u32>,
        sampled_receive_ns: Option<u64>,
        environment: Option<String>,
    ) -> PublicObservation {
        let source = &event.source;
        let id = source.native_sequence;
        let (native_parent, first_sequence) = match &event.content {
            Content::Depth { first, parent, .. } => (Some(*parent), Some(*first)),
            _ => (None, None),
        };
        PublicObservation {
            stream: source.stream,
            epoch: self.ingress_epoch,
            connection,
            sampled_receive_ns,
            environment,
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
            native_parent,
            first_sequence,
            event_ms: source.event_ms,
            transaction_ms: source.transaction_ms,
            payload_sha256: evidence_sha256.to_owned(),
        }
    }
    /// The frame the kernel commits for one decoded public frame, and
    /// whether a snapshot bridge is awaited once it is committed. `event` is
    /// the decoded event with its source identity
    /// (`MarketAdapter::observation`). `Ok((None, _))`: nothing to commit.
    /// `Err`: a malformed non-book frame. Book protocol violations become
    /// `BookInvalid` facts.
    pub(crate) fn canonical_frame(
        &self,
        state: &State,
        event: std::result::Result<(Event, PublicObservation), Reject>,
        evidence_sha256: String,
        receive_ns: u64,
    ) -> Result<(Option<Frame>, bool)> {
        let (facts, observation) = match event {
            Ok((event, observation)) => (
                self.facts(&state.book, event, receive_ns),
                Some(observation),
            ),
            Err(reject) => (Err(reject), None),
        };
        let exchange_time_ns = observation
            .as_ref()
            .map(exchange_time_ns)
            .transpose()?
            .flatten();
        let (mut facts, awaiting_bridge) = match facts {
            Ok(facts) => facts,
            Err(Reject::Frame(e)) => return Err(e),
            Err(Reject::Book(e)) => (vec![Fact::BookInvalid(e)], self.awaiting_bridge),
        };
        // A depth update that only certifies the bridge carries no fact and
        // is still committed, as the source identity that certifies it.
        let bridged = self.awaiting_bridge
            && !awaiting_bridge
            && observation
                .as_ref()
                .is_some_and(|o| o.stream == PublicStream::DepthDelta);
        if facts.is_empty() && !bridged {
            return Ok((None, awaiting_bridge));
        }
        let source = observation
            .as_ref()
            .map_or("public/depth", |o| o.stream.source())
            .to_string();
        let sequence = state
            .source_sequences
            .get(&source)
            .map_or(0, |(sequence, _)| *sequence)
            .checked_add(1)
            .ok_or("public source sequence overflow")?;
        facts.extend(observation.map(Fact::PublicObservation));
        Ok((
            Some(Frame {
                epoch: self.ingress_epoch,
                run_id: format!("{}:public:{}", self.identity.instrument, self.ingress_epoch),
                identity: self.identity.clone(),
                source,
                sequence,
                receive_ns,
                wall_time_ns: 0,
                exchange_time_ns,
                evidence_hash: evidence_sha256,
                facts,
            }),
            awaiting_bridge,
        ))
    }
    /// The facts of `event` given the kernel's book, and whether a snapshot
    /// bridge is awaited after them.
    fn facts(
        &self,
        book: &Book,
        event: Event,
        receive_ns: u64,
    ) -> std::result::Result<(Vec<Fact>, bool), Reject> {
        let sequence = event.source.native_sequence;
        match event.content {
            Content::Snapshot { bids, asks } => {
                // The snapshot is known depth down to its deepest bid and up
                // to its deepest ask, as the book recomputes after every
                // delta. Its best prices are not the bound: a first delta
                // that removes the best bid or ask must not invalidate the
                // book.
                let (Some(bid_floor), Some(ask_ceiling)) = (
                    bids.iter().map(|l| l.price).min(),
                    asks.iter().map(|l| l.price).max(),
                ) else {
                    return Err(Reject::Book("empty snapshot side".into()));
                };
                let snapshot = Snapshot {
                    epoch: book
                        .epoch
                        .checked_add(1)
                        .ok_or_else(|| Reject::Book("epoch overflow".into()))?,
                    sequence,
                    receive_ns,
                    bids,
                    asks,
                    coverage: Coverage {
                        bid_floor,
                        ask_ceiling,
                    },
                };
                Ok((vec![Fact::BookSnapshot(snapshot)], true))
            }
            Content::Depth {
                first,
                parent,
                bids,
                asks,
            } => {
                if book.invalid.is_some() {
                    return Err(Reject::Book("Binance snapshot required".into()));
                }
                if sequence < book.sequence
                    || (!self.awaiting_bridge && sequence == book.sequence)
                {
                    return Ok((vec![], self.awaiting_bridge));
                }
                if self.awaiting_bridge {
                    if first > book.sequence {
                        return Err(Reject::Book("Binance snapshot bridge missing".into()));
                    }
                    if sequence == book.sequence {
                        return Ok((vec![], false));
                    }
                } else if parent != book.sequence {
                    return Err(Reject::Book("Binance depth parent gap".into()));
                }
                Ok((
                    vec![Fact::BookDelta(Delta {
                        epoch: book.epoch,
                        parent_sequence: book.sequence,
                        sequence,
                        receive_ns,
                        bids,
                        asks,
                    })],
                    false,
                ))
            }
            Content::Trade(trade) => Ok((vec![Fact::PublicTrade(trade)], self.awaiting_bridge)),
            Content::Facts(facts) => Ok((facts, self.awaiting_bridge)),
        }
    }
}
