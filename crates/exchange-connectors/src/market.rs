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
    /// accepted event: no reconnect repeats them, so under the protocol
    /// reading this stays 0 (a resent book ticker `u`, two marks of one
    /// event time, a gateway clock behind the last mark).
    pub within_connection: u64,
}
// The adapter appends PublicObservation after checking the source sequence.
// Reserve its slot here, after admission, so the ingress queue stays compact.
fn single_fact(fact: Fact) -> Vec<Fact> {
    let mut facts = Vec::with_capacity(2);
    facts.push(fact);
    facts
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
    pub(crate) fn count_redelivery(
        &mut self,
        observation: &PublicObservation,
        cursor: &mm_core::input::PublicCursor,
    ) {
        let count = self.redeliveries.entry(observation.stream).or_default();
        count.dropped = count.dropped.saturating_add(1);
        if observation.epoch == cursor.epoch {
            count.within_connection = count.within_connection.saturating_add(1);
        }
    }
    pub fn redeliveries(
        &self,
    ) -> &std::collections::BTreeMap<mm_core::input::PublicStream, Redeliveries> {
        &self.redeliveries
    }
    pub(crate) fn epoch(&self) -> u64 {
        self.ingress_epoch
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
        evidence_sha256: String,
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
                PublicStream::BookTicker => format!("ticker:{id}"),
            },
            native_sequence: Some(id),
            native_parent,
            first_sequence,
            event_ms: source.event_ms,
            transaction_ms: source.transaction_ms,
            payload_sha256: evidence_sha256,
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
        event: std::result::Result<(Event, PublicObservation), (Reject, String)>,
        receive_ns: u64,
    ) -> Result<(Option<Frame>, bool)> {
        let (facts, observation, rejected_hash) = match event {
            Ok((event, observation)) => (
                self.facts(&state.book, event, receive_ns),
                Some(observation),
                None,
            ),
            Err((reject, hash)) => (Err(reject), None, Some(hash)),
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
        // Only committed records need both the frame and observation hash.
        let evidence_hash = match observation {
            Some(observation) => {
                let hash = observation.payload_sha256.clone();
                facts.push(Fact::PublicObservation(observation));
                hash
            }
            None => rejected_hash.ok_or("missing rejected public evidence")?,
        };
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
                evidence_hash,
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
                // to its deepest ask for this whole continuous epoch. Its best prices are not the bound: a first delta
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
                Ok((single_fact(Fact::BookSnapshot(snapshot)), true))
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
                if sequence < book.sequence || (!self.awaiting_bridge && sequence == book.sequence)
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
                    single_fact(Fact::BookDelta(Delta {
                        epoch: book.epoch,
                        parent_sequence: book.sequence,
                        sequence,
                        receive_ns,
                        bids,
                        asks,
                    })),
                    false,
                ))
            }
            Content::Trade(trade) => Ok((single_fact(Fact::PublicTrade(trade)), self.awaiting_bridge)),
            Content::Ticker(ticker) => Ok((single_fact(Fact::Ticker(ticker)), self.awaiting_bridge)),
            Content::Facts(facts) => Ok((facts, self.awaiting_bridge)),
        }
    }
}

#[cfg(test)]
mod eth_book {
    use super::*;
    use crate::protocol::market::Scope;
    use mm_core::Units;

    // Offline wire fixtures only. Runtime units come from the instrument rules.
    fn snapshot() -> (Scope, MarketAdapter, Book) {
        let identity = Identity {
            venue: "binance".into(),
            account: "offline".into(),
            instrument: "ETHUSDC".into(),
            settlement_currency: "USDC".into(),
            rules_version: 1,
            model_version: 1,
            mandate_version: 1,
        };
        let units = Units {
            price_decimals: 2,
            quantity_decimals: 3,
            tick: 1,
            lot: 1,
        };
        let scope = Scope::new(&identity, units);
        let mut adapter = MarketAdapter {
            identity,
            awaiting_bridge: false,
            ingress_epoch: 1,
            redeliveries: Default::default(),
        };
        let mut book = Book::new(units).unwrap();
        let event = scope.snapshot(br#"{"lastUpdateId":100,"bids":[["3000.00","1.000"],["2999.99","0.002"]],"asks":[["3000.01","0.200"],["3000.02","2.000"]]}"#).unwrap().event.unwrap();
        let (facts, waiting) = adapter.facts(&book, event, 1).unwrap();
        let [Fact::BookSnapshot(s)] = &facts[..] else {
            panic!()
        };
        book.snapshot(s).unwrap();
        assert!(waiting);
        adapter.set_awaiting_bridge(waiting);
        (scope, adapter, book)
    }

    fn depth(scope: &Scope, first: u64, last: u64, parent: u64) -> Event {
        let wire = format!(
            r#"{{"stream":"ethusdc@depth@100ms","data":{{"e":"depthUpdate","s":"ETHUSDC","E":20,"T":19,"U":{first},"u":{last},"pu":{parent},"b":[["3000.00","0.731"]],"a":[["3000.01","0"]]}}}}"#
        );
        scope.frame(&wire, 2).unwrap().event.unwrap()
    }

    #[test]
    fn bridge_requires_overlap_then_exact_parent() {
        let (scope, mut adapter, book) = snapshot();
        let get = |a: &MarketAdapter, x, y, z| a.facts(&book, depth(&scope, x, y, z), 2);
        assert!(matches!(get(&adapter,90,99,89), Ok((v,true)) if v.is_empty()));
        assert!(matches!(get(&adapter, 101, 105, 100), Err(Reject::Book(_))));
        assert!(matches!(get(&adapter,90,100,89), Ok((v,false)) if v.is_empty()));
        adapter.set_awaiting_bridge(false);
        assert!(matches!(get(&adapter, 101, 105, 99), Err(Reject::Book(_))));
        assert!(matches!(get(&adapter,101,105,100), Ok((v,false)) if v.len()==1));
    }

    #[test]
    fn delayed_trade_does_not_reapply_absolute_depth() {
        let (scope, mut adapter, mut book) = snapshot();
        let (facts, waiting) = adapter.facts(&book, depth(&scope, 98, 103, 97), 2).unwrap();
        assert!(!waiting);
        adapter.set_awaiting_bridge(waiting);
        let [Fact::BookDelta(d)] = &facts[..] else {
            panic!()
        };
        book.delta(d).unwrap();
        assert_eq!(book.bids.last_key_value(), Some((&300000, &731)));
        assert_eq!(book.asks.first_key_value(), Some((&300002, &2000)));
        let event = scope.frame(r#"{"stream":"ethusdc@aggTrade","data":{"e":"aggTrade","s":"ETHUSDC","E":169,"T":19,"a":900,"p":"3000.00","q":"0.269","nq":"0.250","f":1,"l":2,"m":true}}"#,3).unwrap().event.unwrap();
        assert_eq!(event.source.transaction_ms, Some(19));
        let (facts, _) = adapter.facts(&book, event, 3).unwrap();
        let [Fact::PublicTrade(t)] = &facts[..] else {
            panic!()
        };
        assert_eq!(
            (t.side, t.quantity, t.normal_quantity),
            (-1, 269, Some(250))
        );
        assert!(
            adapter
                .facts(&book, depth(&scope, 98, 103, 97), 4)
                .unwrap()
                .0
                .is_empty()
        );
        assert_eq!(book.sequence, 103);
    }

    #[test]
    fn crossed_ask_cannot_commit_a_partial_bid_change() {
        let (scope, adapter, mut book) = snapshot();
        let mut event = depth(&scope, 98, 103, 97);
        let Content::Depth { asks, .. } = &mut event.content else {
            panic!()
        };
        asks.push(mm_core::facts::Level {
            price: 300000,
            quantity: 1,
        });
        let (facts, _) = adapter.facts(&book, event, 2).unwrap();
        let [Fact::BookDelta(d)] = &facts[..] else {
            panic!()
        };
        assert!(book.delta(d).is_err());
        assert!(book.invalid.is_some());
        assert_eq!(book.sequence, 100);
        assert_eq!(book.bids.last_key_value(), Some((&300000, &1000)));
        assert_eq!(book.asks.first_key_value(), Some((&300001, &200)));
    }

    #[test]
    fn eth_ticker_is_independent_of_depth_and_rejects_foreign_payload() {
        let (scope, adapter, book) = snapshot();
        let raw = r#"{"stream":"ethusdc@bookTicker","data":{"e":"bookTicker","u":110,"s":"ETHUSDC","b":"2999.99","B":"0.002","a":"3000.01","A":"0.200","T":20,"E":21}}"#;
        let frame = scope.frame(raw, 2).unwrap();
        assert_eq!(frame.evidence_sha256, "3a09018602a4c097c69225444adaaf99469d828903d482febdb2ea4106278e3b");
        let event = frame.event.unwrap();
        assert!(matches!(&event.content, Content::Ticker(_)));
        let (facts, waiting) = adapter.facts(&book, event, 2).unwrap();
        assert!(waiting);
        assert!(facts.capacity() > facts.len());
        let [Fact::Ticker(t)] = &facts[..] else {
            panic!()
        };
        assert_eq!((t.bid, t.bid_quantity), (299999, 2));
        assert_eq!(book.sequence, 100);
        assert!(matches!(
            scope
                .frame(&raw.replace("ETHUSDC", "ETHUSDT"), 3)
                .unwrap()
                .event,
            Err(Reject::Book(_))
        ));
    }
    #[test]
    fn eth_burst_preserves_snapshots_and_absolute_quantities() {
        let (scope, mut adapter, mut book) = snapshot();
        let initial = book.clone();
        let mut previous = 100;
        // Repeated absolute updates, quantity changes and absent deletes.
        for n in 0..10_000u64 {
            let id = previous + 1;
            let first = if n == 0 { previous } else { id };
            let qty = 1 + (n / 2) % 999;
            let raw = format!(r#"{{"stream":"ethusdc@depth@100ms","data":{{"e":"depthUpdate","s":"ETHUSDC","E":{id},"T":{id},"U":{first},"u":{id},"pu":{previous},"b":[["3000.00","0.{qty:03}"]],"a":[["3000.01","0"]]}}}}"#);
            let event = scope.frame(&raw, id).unwrap().event.unwrap();
            let (facts, waiting) = adapter.facts(&book, event, id).unwrap();
            assert!(!waiting);
            adapter.set_awaiting_bridge(waiting);
            let [Fact::BookDelta(delta)] = &facts[..] else { panic!() };
            let before = book.clone();
            book.delta(delta).unwrap();
            assert_eq!(book.sequence, id);
            assert_eq!(book.shares_queue_depth(&before), n % 2 == 1);
            assert_eq!(book.bids.last_key_value(), Some((&300000, &(qty as i64))));
            assert_eq!(book.asks.first_key_value(), Some((&300002, &2000)));
            previous = id;
        }
        assert_eq!(initial.bids.last_key_value(), Some((&300000, &1000)));
        assert_eq!(initial.asks.first_key_value(), Some((&300001, &200)));
        assert!(matches!(adapter.facts(&book, depth(&scope,previous+2,previous+2,previous+1),previous+2), Err(Reject::Book(_))));
    }


    #[test]
    #[ignore = "requires an ETHUSDC native capture and paired stage records"]
    fn replay_eth_native_capture() {
        use sha2::{Digest,Sha256};
        use std::{path::PathBuf,time::Instant};
        let root=PathBuf::from(std::env::var_os("ETH_CAPTURE").unwrap());
        let raw=std::fs::read_to_string(root.join("native.tsv")).unwrap();
        let stages=std::fs::read_to_string(root.join("stages.tsv")).unwrap();
        let frames:Vec<_>=raw.lines().map(|line| {
            let mut fields=line.splitn(4,'\t');
            (fields.next().unwrap().parse::<u64>().unwrap(),fields.nth(2).unwrap())
        }).collect();
        let seq:Vec<_>=stages.lines().map(|line|line.split_whitespace().nth(5).unwrap().parse::<u64>().unwrap()).collect();
        // The reader may already have drained a burst when the consumer stops.
        // Certify the entire applied prefix against both clocks. Keep and
        // report the uncommitted suffix separately, never assign it decisions.
        let visibility=std::fs::read_to_string(root.join("visibility.tsv")).unwrap();
        assert_eq!(visibility.lines().count(),seq.len());
        assert!(!seq.is_empty() && frames.len()>=seq.len());
        for ((frame,stage),visible) in raw.lines().zip(stages.lines()).zip(visibility.lines()) {
            let decoded=frame.split('\t').nth(2).unwrap().parse::<u64>().unwrap();
            let start=stage.split_whitespace().next().unwrap().parse::<u64>().unwrap();
            let mut clock=visible.split_whitespace().map(|x|x.parse::<u64>().unwrap());
            let read=clock.next().unwrap();
            assert!(decoded<=read && read<=start);
            assert_eq!(clock.next(),Some(start));
        }
        eprintln!("applied={} uncommitted_suffix={}",seq.len(),frames.len()-seq.len());
        let replay=|| {
            let (scope,mut adapter,fixture)=snapshot();
            let mut book=Book::new(fixture.units).unwrap();
            adapter.set_awaiting_bridge(false);
            let mut digest=Sha256::new();
            let mut costs=Vec::with_capacity(seq.len());
            let mut done=0u64;
            let mut delay=Vec::with_capacity(seq.len());
            for (i,(&(at,line),&expected)) in frames.iter().zip(&seq).enumerate() {
                let now=Instant::now();
                let frame=if i==0 {scope.snapshot(line.as_bytes())} else {scope.frame(line,at)}.unwrap();
                let (facts,waiting)=adapter.facts(&book,frame.event.unwrap(),at).unwrap();
                for fact in facts {
                    match fact {
                        Fact::BookSnapshot(s)=>book.snapshot(&s).unwrap(),
                        Fact::BookDelta(d)=>book.delta(&d).unwrap(),
                        _=>{}
                    }
                }
                adapter.set_awaiting_bridge(waiting);
                let cost=now.elapsed().as_nanos() as u64;
                costs.push(cost);
                done=done.max(at)+cost;
                delay.push(done-at);
                assert_eq!(book.sequence,expected,"frame {i}");
                digest.update(frame.evidence_sha256);
                digest.update(book.sequence.to_le_bytes());
                for (p,q) in [book.bids.last_key_value().unwrap(),book.asks.first_key_value().unwrap()] {
                    digest.update(p.to_le_bytes());
                    digest.update(q.to_le_bytes());
                }
            }
            assert!(!adapter.awaiting_bridge);
            let hash=format!("{:x}",digest.finalize());
            for (name,values) in [("service",costs),("virtual_completion",delay)] {
                let mut values=values;
                values.sort_unstable();
                let n=values.len();
                println!("{name} {hash} {n} p50/p99/max ns {} {} {}",values[n/2],values[n*99/100],values[n-1]);
            }
            hash
        };
        assert_eq!(replay(),replay());
    }
}
