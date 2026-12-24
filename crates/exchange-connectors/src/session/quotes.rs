//! Queued best quotes with nothing between them are applied in one commit.
//! Each is reduced in order with its own receipt and evidence. What acts on
//! the account runs once, at the last of them, and a quote that would have
//! made it act ends the run there.
use super::*;
use mm_core::{engine::{QuoteRun, State}, input::PublicStream};
use std::sync::Arc;

/// One decoded public frame as its stream worker received it.
pub(crate) struct PublicArrival {
    pub frame: PublicFrame,
    pub receive_ns: u64,
    pub connection: Option<u32>,
    pub wall_time_ns: Option<u64>,
    pub sampled_receive_ns: Option<u64>,
}

impl Session {
    /// Applies `first`. If it is a quote, `next` may hand over the following
    /// arrival when that is already queued, with the time it is applied at:
    /// it is asked with the state the last quote left, never waits, and ends
    /// the run with None. Each quote keeps its own apply time. An arrival
    /// that is no plain quote is applied on its own after the run.
    pub(crate) fn public_arrivals_at(
        &mut self,
        engine: &mut Engine,
        first: PublicArrival,
        apply_ns: u64,
        next: &mut dyn FnMut(&State) -> Option<(PublicArrival, u64)>,
    ) -> Result<()> {
        self.check_engine(engine)?;
        if !self.continues_quotes(engine.state(), &first) {
            return self.public_decoded_at(engine, first, apply_ns);
        }
        crate::stage_marks::stamp(crate::stage_marks::Mark::Decode);
        let mut run = match engine.begin_quotes() {
            Ok(run) => run,
            Err(reason) => return Err(Self::refuse_public(engine, reason)?),
        };
        let (mut arrival, mut at) = (first, apply_ns);
        let mut after = None;
        let mut refused = None;
        let mut whole = true;
        loop {
            let frame = match self.quote_frame(run.state(), arrival) {
                Ok(frame) => frame,
                Err(reason) => { refused = Some(reason); break; }
            };
            if run.push(Arc::new(frame), at).is_err() {
                whole = false;
                break;
            }
            if !run.has_room() || self.quote_needs_review(&run, at) { break; }
            let Some((queued, queued_at)) = next(run.state()) else { break };
            if !self.continues_quotes(run.state(), &queued) {
                after = Some((queued, queued_at));
                break;
            }
            (arrival, at) = (queued, queued_at);
        }
        let mut result = if run.is_empty() { Ok(()) } else { self.commit_run(engine, run, whole) };
        if let Some(reason) = refused {
            let reason = Self::refuse_public(engine, reason)?;
            result = result.and(Err(reason));
        }
        if let Some((arrival, at)) = after {
            result = result.and(self.public_decoded_at(engine, arrival, at));
        }
        result
    }

    /// Whether the arrival is the next quote of an unbroken quote stream.
    /// Redeliveries, new connections and gaps take the ordinary path.
    fn continues_quotes(&self, state: &State, arrival: &PublicArrival) -> bool {
        let Ok(PublicEvent { source, content: Content::Ticker(_) }) = &arrival.frame.event else { return false };
        source.stream == PublicStream::BookTicker
            && arrival.sampled_receive_ns.is_none_or(|sampled| sampled <= arrival.receive_ns)
            && arrival.connection.is_none_or(|connection| self.last_public_connection == Some(connection))
            && state.last_ticker.as_ref().is_some_and(|last| last.receive_ns < arrival.receive_ns)
            && state.public_sources.get(PublicStream::BookTicker.source()).is_some_and(|cursor| {
                cursor.epoch == self.market.epoch() && !cursor.identified_gap()
                    && cursor.accepted_through.is_some_and(|id| id < source.native_sequence)
                    && cursor.native_sequence.is_some_and(|id| id < source.native_sequence)
            })
            // Each frame funds one bounded chunk of a pending queue filter.
            && !Self::filter_pending(state)
    }

    fn filter_pending(state: &State) -> bool {
        state.execution.orders.values().any(|order| order.removal_pending())
    }

    fn quote_frame(&self, state: &State, arrival: PublicArrival) -> Result<Frame> {
        let PublicArrival { frame, receive_ns, connection, wall_time_ns, sampled_receive_ns } = arrival;
        let event = frame.event.map_err(|_| "a refused frame is no quote")?;
        let observation = self.market.observation(&event, frame.evidence_sha256, connection, sampled_receive_ns,
            connection.map(|_| self.binding.environment.as_str().into()));
        let (frame, _) = self.market.canonical_frame(state, Ok((event, observation)), receive_ns)?;
        let mut frame = frame.ok_or("a quote carries its ticker")?;
        frame.wall_time_ns = wall_time_ns.unwrap_or(0);
        Ok(frame)
    }

    /// What a commit of this quote alone would have made the session act on:
    /// a new halt, a crossed Maker, a resting risk no longer covered.
    fn quote_needs_review(&self, run: &QuoteRun, now: u64) -> bool {
        let (before, state) = (run.base(), run.state());
        before.halted != state.halted || before.reduce_halts != state.reduce_halts
            || (state.active_orders().len() != 0
                && (Self::filter_pending(state)
                    || !state.crossed_orders(now).is_ok_and(|orders| orders.is_empty())
                    || self.resting_risk(state, now).is_err()))
    }

    fn commit_run(&mut self, engine: &mut Engine, run: QuoteRun, whole: bool) -> Result<()> {
        let frames = if whole {
            // The clock of the last quote's apply time.
            let apply_ns = run.state().clock_ns;
            let receive_ns = run.state().last_ticker.as_ref().map_or(0, |ticker| ticker.receive_ns);
            match engine.commit_quotes(run) {
                Ok(_) => {
                    crate::stage_marks::stamp(crate::stage_marks::Mark::Book);
                    self.last_public_transport_ns = receive_ns;
                    let source = ReviewSource {
                        name: PublicStream::BookTicker.source().into(), ingress_receive_ns: Some(receive_ns),
                    };
                    return match self.refresh_health(engine, apply_ns)
                        .and_then(|_| self.review_frame(engine, source, apply_ns))
                    {
                        Ok(()) => Ok(()),
                        Err(reason) => Err(Self::refuse_public(engine, reason)?),
                    };
                }
                Err((_, frames)) => frames,
            }
        } else { run.into_frames() };
        // Nothing of the run was committed. Alone, each valid quote commits
        // and the refused one raises its own fault.
        let mut result = Ok(());
        for (frame, apply_ns) in frames {
            let previous = std::mem::replace(&mut self.last_public_transport_ns, frame.receive_ns);
            if let Err(reason) = self.apply_frame(engine, Arc::clone(&frame), apply_ns, true, true) {
                if engine.state().source_sequences.get(&frame.source)
                    .is_none_or(|(sequence, _)| *sequence != frame.sequence)
                {
                    self.last_public_transport_ns = previous;
                }
                let reason = Self::refuse_public(engine, reason)?;
                result = result.and(Err(reason));
            }
        }
        result
    }
}
