//! Full-chain stage marks of one received record (final design §12.3):
//! `t_receive` is the record's receive time; every later mark is the
//! monotonic time from it, stamped where the stage completes on this
//! thread (the single core writer). The daemon starts the record, the
//! session/driver/execution stamp, and the daemon records receive→mark into
//! the latency windows (P50/P95/P99/P99.9 come from those histograms).
//! Marks across processes or the venue are not differenced here. The order
//! write runs on its own thread after the turn that prepared it: its
//! durable attempt, socket handoff and response are timed per command
//! (`execution::SendTrace`), not by a mark of the turn.
use std::{cell::RefCell, time::Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mark {
    /// The external message validated and decoded.
    Decode,
    /// Canonical book/account facts committed by the core.
    Book,
    /// The joint observation and time advance complete.
    Observe,
    /// Candidates, error bounds and ranking computed.
    Decide,
    /// The economic proposal complete.
    Plan,
    /// Risk/fee/model/budget/authority admission complete.
    Admit,
    /// A private event applied.
    Private,
    /// Venue query, private facts and ledger reconciled.
    Reconciled,
}
impl Mark {
    // Exhaustive at compile time: a newly added stage cannot silently
    // contaminate the first (Decode) latency histogram.
    fn index(self) -> usize {
        match self {
            Self::Decode => 0,
            Self::Book => 1,
            Self::Observe => 2,
            Self::Decide => 3,
            Self::Plan => 4,
            Self::Admit => 5,
            Self::Private => 6,
            Self::Reconciled => 7,
        }
    }
}
pub const MARKS: [Mark; 8] = [
    Mark::Decode,
    Mark::Book,
    Mark::Observe,
    Mark::Decide,
    Mark::Plan,
    Mark::Admit,
    Mark::Private,
    Mark::Reconciled,
];
struct Marks {
    started: Instant,
    /// Receive → start of processing (the ingress lag).
    lag_ns: u64,
    at: [Option<u64>; 8],
}
thread_local! {
    static CURRENT: RefCell<Option<Marks>> = const { RefCell::new(None) };
}
/// Starts the marks of the first record of a turn, received `lag_ns`
/// before now (a turn's later records keep the oldest receive: the marks
/// measure the worst record of the turn).
pub fn begin_if_idle(lag_ns: u64) {
    if CURRENT.with(|c| c.borrow().is_some()) {
        return;
    }
    begin(lag_ns);
}
/// Starts the marks of a record received `lag_ns` before now.
pub fn begin(lag_ns: u64) {
    CURRENT.with(|c| {
        *c.borrow_mut() = Some(Marks {
            started: Instant::now(),
            lag_ns,
            at: [None; 8],
        })
    });
}
/// Stamps `mark` (receive → now) if a record is being processed. The
/// latest completion counts, so a batch cannot hide its slower later work.
pub fn stamp(mark: Mark) {
    CURRENT.with(|c| {
        if let Some(m) = c.borrow_mut().as_mut() {
            let i = mark.index();
            let elapsed = u64::try_from(m.started.elapsed().as_nanos()).unwrap_or(u64::MAX);
            m.at[i] = Some(m.lag_ns.saturating_add(elapsed));
        }
    });
}
/// Ends the record: receive → mark (ns) of every mark it reached.
pub fn finish() -> Vec<(Mark, u64)> {
    CURRENT.with(|c| {
        c.borrow_mut().take().map_or_else(Vec::new, |m| {
            MARKS
                .iter()
                .zip(m.at)
                .filter_map(|(mark, at)| at.map(|ns| (*mark, ns)))
                .collect()
        })
    })
}
