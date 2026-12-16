use super::*;

/// The two streams' ingress queues, taken in receive order (SYSTEM_INVARIANTS:
/// the local receive sequence defines the processing order). Each queue is
/// bounded on its own, so a full public queue never refuses a private
/// record; each keeps its stream's order (one worker per queue). The record
/// taken next is the earlier received of the two queue heads, the private
/// one on a tie. With one head only, a frame the other worker has stamped
/// earlier but not yet handed over (`stream::Options::inflight`) is waited
/// for: it is the next record of that queue. A worker's end is ordered at
/// the moment it was taken off its queue.
pub(super) struct Ingress {
    /// [public, private].
    queues: [mpsc::Receiver<Handed>; 2],
    /// Each queue's head, taken off the queue but not yet handed out, with
    /// its place in the receive order.
    heads: [Option<(Handed, u64)>; 2],
    /// Queues whose worker is gone and which are empty.
    closed: [bool; 2],
    /// Receive stamps of the frames each worker has read and not yet handed
    /// over (0: none), [public, private].
    inflight: [Arc<std::sync::atomic::AtomicU64>; 2],
    /// The stream workers' clock: `base_ns` plus the time since `origin`.
    origin: Instant,
    base_ns: u64,
}

impl Ingress {
    pub(super) fn new(
        public: mpsc::Receiver<Handed>,
        private: mpsc::Receiver<Handed>,
        inflight: [Arc<std::sync::atomic::AtomicU64>; 2],
        origin: Instant,
        base_ns: u64,
    ) -> Self {
        Self {
            queues: [public, private],
            heads: [None, None],
            closed: [false, false],
            inflight,
            origin,
            base_ns,
        }
    }

    /// Takes the head of queue `side` off it if none is held.
    fn fill(&mut self, side: usize) {
        if self.heads[side].is_none() && !self.closed[side] {
            match self.queues[side].try_recv() {
                Ok(handed) => {
                    let order = match &handed {
                        Ok((record, _)) => record.receive_ns,
                        Err(_) => self.base_ns.saturating_add(
                            u64::try_from(self.origin.elapsed().as_nanos()).unwrap_or(u64::MAX),
                        ),
                    };
                    self.heads[side] = Some((handed, order));
                }
                Err(mpsc::TryRecvError::Disconnected) => self.closed[side] = true,
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
    }

    /// The side whose held head is taken next, with private winning a tie,
    /// among the heads already held.
    fn first(&self) -> Option<usize> {
        match (&self.heads[0], &self.heads[1]) {
            (Some((_, public)), Some((_, private))) => Some(if public < private { 0 } else { 1 }),
            (Some(_), None) => Some(0),
            (None, Some(_)) => Some(1),
            (None, None) => None,
        }
    }

    /// The side whose head is taken next, if it may be taken now. The other
    /// worker's stamp is read before its queue is: a frame stamped before
    /// that read is either queued by then or still stamped, and one stamped
    /// after it was received after the held head.
    fn ready(&mut self) -> Option<usize> {
        let stamps = [0, 1].map(|side| self.inflight[side].load(Ordering::SeqCst));
        self.fill(0);
        self.fill(1);
        let side = self.first()?;
        let other = 1 - side;
        let order = self.heads[side].as_ref().map_or(0, |(_, order)| *order);
        let waiting = self.heads[other].is_none()
            && !self.closed[other]
            && stamps[other] != 0
            && stamps[other] < order;
        (!waiting).then_some(side)
    }

    /// Whether a record may be taken now: Disconnected once both workers are
    /// gone and nothing of theirs is left.
    pub(super) fn poll(&mut self) -> std::result::Result<(), mpsc::TryRecvError> {
        if self.ready().is_some() {
            Ok(())
        } else if self.closed == [true, true] && self.first().is_none() {
            Err(mpsc::TryRecvError::Disconnected)
        } else {
            Err(mpsc::TryRecvError::Empty)
        }
    }

    /// The next record in receive order.
    pub(super) fn next(&mut self) -> std::result::Result<Handed, mpsc::TryRecvError> {
        self.poll()?;
        let side = self.first().ok_or(mpsc::TryRecvError::Empty)?;
        self.heads[side].take().map(|(handed, _)| handed).ok_or(mpsc::TryRecvError::Empty)
    }

    /// Whether anything of the public stream is still queued.
    pub(super) fn public_queued(&mut self) -> bool {
        self.fill(0);
        self.heads[0].is_some()
    }

    /// Whether any record is held or queued, whether or not it may be
    /// taken yet.
    pub(super) fn queued(&mut self) -> bool {
        self.fill(0);
        self.fill(1);
        self.first().is_some()
    }

    /// Place in the receive order of the record taken next among the heads
    /// already held, without taking anything off the queues.
    pub(super) fn held_receive_ns(&self) -> Option<u64> {
        self.first()
            .and_then(|side| self.heads[side].as_ref().map(|(_, order)| *order))
    }
}
