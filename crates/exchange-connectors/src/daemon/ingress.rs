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

impl Ingress {
    /// At most one corroborating ORDER delta may precede the fee.
    /// Each handoff must be the next record in global receive order.
    pub(super) fn take_fee_evidence(&mut self, connection: u32, lite: &crate::private::Fill,
        account: impl FnOnce(&crate::private::AccountUpdate) -> bool,
    ) -> std::result::Result<(Handed, bool), &'static str> {
        match self.ready() {
            Some(1) => {}
            Some(_) => return Err("public_first"),
            None => return Err("not_ready"),
        }
        let (record, _) = self.heads[1].as_ref().ok_or("no_head")?.0.as_ref().map_err(|_| "worker")?;
        if record.connection != connection { return Err("connection"); }
        let stream::Body::Private(packet) = &record.body else { return Err("transport") };
        let packet = packet.as_ref().as_ref().map_err(|_| "decode")?;
        if packet.foreign || packet.unknown { return Err("scope"); }
        let delta = match (packet.event.as_str(), packet.fills.as_slice()) {
            ("ORDER_TRADE_UPDATE", [full]) if completes_fee(lite, full) => false,
            ("ACCOUNT_UPDATE", []) if packet.transaction_ms == Some(lite.event_ms)
                && packet.account.as_ref().is_some_and(account) => true,
            ("ACCOUNT_UPDATE", _) => return Err("account_unpaired"),
            ("ORDER_TRADE_UPDATE", _) => return Err("order_unpaired"),
            _ => return Err("other_private"),
        };
        self.heads[1].take().map(|(frame, _)| (frame, delta)).ok_or("no_head")
    }
}

fn completes_fee(a: &crate::private::Fill, b: &crate::private::Fill) -> bool {
    a.fee.is_none() && b.fee.is_some() && b.maker == Some(true)
        && a.maker != Some(false) && a.symbol == b.symbol && a.external_id == b.external_id
        && a.exchange_order_id == b.exchange_order_id && a.client_id == b.client_id
        && a.side == b.side && a.quantity == b.quantity && a.price == b.price
}

#[test]
fn adjacent_fee_requires_same_execution_and_explicit_commission() {
    let lite = crate::private::Fill {
        external_id: "454184466".into(), client_id: None, exchange_order_id: "order".into(),
        symbol: "SOLUSDC".into(), side: 1, quantity: 9, price: 6045,
        fee: None, fee_residual: 0, fee_currency: None, maker: Some(true),
        event_ms: 1, evidence_hash: String::new(),
    };
    let mut full = lite.clone();
    assert!(!completes_fee(&lite, &full));
    full.fee = Some(0);
    assert!(completes_fee(&lite, &full));
    full.fee = Some(1);
    assert!(completes_fee(&lite, &full));
    full.quantity += 1;
    assert!(!completes_fee(&lite, &full));
    full.quantity = lite.quantity;
    full.external_id.push('0');
    assert!(!completes_fee(&lite, &full));
}
