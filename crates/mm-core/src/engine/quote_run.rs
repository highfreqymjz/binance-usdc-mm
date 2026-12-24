//! Queued quotes of one connection, reduced in receive order and committed
//! as one record. Every frame passes through the ordinary reducer, so the
//! state equals the one left by the same frames committed one by one at the
//! same apply time.
use super::*;
use crate::input::{Fact, Frame, PublicStream};
use crate::joint::timing;
use std::time::{Duration, Instant};

/// Whether `frame` is one current best quote and nothing else.
fn is_quote(frame: &Frame) -> bool {
    let mut seen = [0; 2];
    for fact in &frame.facts {
        match fact {
            Fact::Ticker(ticker) if ticker.receive_ns == frame.receive_ns => seen[0] += 1,
            Fact::PublicObservation(o) if o.stream == PublicStream::BookTicker && !o.historical => seen[1] += 1,
            _ => return false,
        }
    }
    seen == [1; 2] && frame.source == PublicStream::BookTicker.source()
}

impl State {
    /// One quote of a run, exactly as a commit of its own applies it.
    fn apply_quote(&mut self, frame: &Arc<Frame>, applied_ns: u64) -> Result<()> {
        // A proof belongs to one frame's cut, as after a copy.
        self.maker_funding = MakerFunding::default();
        self.apply_committed(&Event::EvidenceApplied {
            frame: Arc::clone(frame), applied_ns, public_transport: true,
        }, &mut None)?;
        self.maker_funding.0 = Some(OnceLock::new());
        Ok(())
    }

    pub(super) fn apply_quotes(&mut self, frames: &[Arc<Frame>], applied_ns: u64) -> Result<()> {
        if frames.len() < 2 || !frames.iter().all(|frame| is_quote(frame))
            || !frames.windows(2).all(|pair| pair[0].epoch == pair[1].epoch)
        {
            return Err("a quote run holds two or more quotes of one source epoch".into());
        }
        frames.iter().try_for_each(|frame| self.apply_quote(frame, applied_ns))
    }

    /// The state one quote inside a committed run left. The run already
    /// counted this work, so the study timers do not see it again.
    pub fn after_run_quote(&self, frame: &Arc<Frame>, applied_ns: u64) -> Result<State> {
        let _quiet = timing::mute();
        let mut next = self.clone();
        next.apply_quote(frame, applied_ns)?;
        Ok(next)
    }
}

/// A run being formed on a private copy of the state. Nothing is visible
/// until `Engine::commit_quotes`.
pub struct QuoteRun {
    base: Arc<State>,
    next: State,
    frames: Vec<Arc<Frame>>,
    /// The journal text of the frames, joined.
    text: String,
    longest: usize,
    applied_ns: u64,
    limit: usize,
    /// Time in the core itself, without the caller's work between quotes.
    busy: Duration,
    phases: [Duration; 8],
}

impl QuoteRun {
    /// The state after the last quote pushed.
    pub fn state(&self) -> &State {
        &self.next
    }
    /// The committed state the run began at.
    pub fn base(&self) -> &State {
        &self.base
    }
    pub fn len(&self) -> usize {
        self.frames.len()
    }
    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }
    /// Whether one more frame as long as the longest fits the record limit.
    pub fn has_room(&self) -> bool {
        // The shell around the frames is shorter than any frame.
        self.text.len().saturating_add(self.longest.saturating_mul(2)) < self.limit
    }
    /// Reduce the next quote. After an error the run cannot be committed.
    pub fn push(&mut self, frame: Arc<Frame>) -> Result<()> {
        let started = Instant::now();
        self.frames.push(Arc::clone(&frame));
        // Only integers and text: nothing a finite check could refuse.
        if !is_quote(&frame) {
            return Err("not a current best quote".into());
        }
        let text = serde_json::to_string(&JournalFrame::of(Some(&self.next), &frame)).map_err(|e| e.to_string())?;
        if !self.text.is_empty() { self.text.push(','); }
        self.text.push_str(&text);
        self.longest = self.longest.max(text.len());
        let encoded = started.elapsed();
        self.next.apply_quote(&frame, self.applied_ns)?;
        let elapsed = started.elapsed();
        self.phases[3] += encoded;
        self.phases[2] += elapsed - encoded;
        self.busy += elapsed;
        Ok(())
    }
    /// The frames given to `push`, in order.
    pub fn into_frames(self) -> Vec<Arc<Frame>> {
        self.frames
    }
}

impl Engine {
    /// Begin a run whose quotes are all applied at `applied_ns`.
    pub fn begin_quotes(&mut self, applied_ns: u64) -> Result<QuoteRun> {
        self.check_wal_risk_headroom()?;
        let started = Instant::now();
        let next = { let _span = timing::COPY.start(); self.state.as_ref().clone() };
        let busy = started.elapsed();
        let mut phases = [Duration::ZERO; 8];
        phases[1] = busy;
        Ok(QuoteRun {
            base: Arc::clone(&self.state), next, frames: Vec::new(), text: String::new(), longest: 0,
            applied_ns, limit: self.journal.max_record(), busy, phases,
        })
    }

    /// Commit the run as one record. The frames come back if it is refused:
    /// nothing was committed then.
    pub fn commit_quotes(&mut self, run: QuoteRun) -> std::result::Result<u64, (String, Vec<Arc<Frame>>)> {
        let mark = Instant::now();
        let QuoteRun { base, next, frames, text, applied_ns, busy, phases, .. } = run;
        if !Arc::ptr_eq(&base, &self.state) || frames.is_empty() {
            return Err(("a quote run must extend the current state".into(), frames));
        }
        drop(base);
        let event = if let [frame] = frames.as_slice() {
            Event::EvidenceApplied { frame: Arc::clone(frame), applied_ns, public_transport: true }
        } else {
            Event::EvidenceRun { frames: frames.clone(), applied_ns }
        };
        // Public observations: neither a hard fact nor an account change.
        debug_assert!(self.observation_only(&event));
        let class = self.journal_class(&event);
        let head = if frames.len() == 1 { "EvidenceApplied" } else { "EvidenceRun" };
        let mut shell_text = String::new();
        let sequence = (|| {
            let pieces = wire(&mut shell_text, &event, &[&text])?;
            let (sequence, hash) = self.journal.propose_embedded(&pieces, &[])?;
            self.committed(event, next, sequence, hash, class, mark - busy, phases, mark, &[head])
        })().map_err(|reason| (reason, frames))?;
        timing::COMMIT.add(busy + mark.elapsed());
        Ok(sequence)
    }
}
