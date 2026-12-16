//! One bounded, process-local event tape for all frozen origins. A cached
//! interval is a prefix reduction, never a rescaled completed observation.
use super::{BookCut, HISTORY_BYTES, Sample};
use crate::control::model::MarketLaw;
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, Weak, atomic::{AtomicUsize, Ordering::Relaxed}},
};

type Depth = BTreeMap<(usize, i64), Option<i64>>;
#[derive(Debug)]
struct View {
    source: Weak<Sample>,
    boundary: Weak<Event>,
    row: Arc<Sample>,
    allocated: Arc<AtomicUsize>,
    bytes: usize,
}
impl Drop for View {
    fn drop(&mut self) {
        self.allocated.fetch_sub(self.bytes, Relaxed);
    }
}
#[derive(Debug)]
enum Event {
    Frame(BookCut, Depth, Mutex<Option<View>>),
    Trade(u64, usize, i64, i64),
}
impl Event {
    fn time(&self) -> u64 {
        match self {
            Self::Frame(b, ..) => b.at,
            Self::Trade(t, ..) => *t,
        }
    }
    fn bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + std::mem::size_of::<[u128; 2]>()
            + match self {
                Self::Frame(b, d, _) => b.level_count() * 16 + d.len() * 64,
                Self::Trade(..) => 0,
            }
    }
}
#[derive(Default, Clone, Debug)]
pub(super) struct Timeline {
    pub(super) law: Option<Arc<MarketLaw>>,
    events: imbl::Vector<Arc<Event>>,
    bytes: usize,
    cached: Arc<AtomicUsize>,
    totals: [u128; 2],
    prefix: imbl::Vector<[u128; 2]>,
}
impl Timeline {
    pub(super) fn clear(&mut self) {
        self.bytes = 0;
        self.events = Default::default();
        self.prefix = Default::default();
        self.totals = [0; 2];
    }
    fn push(&mut self, e: Event) {
        if self.events.back().is_some_and(|v| v.time() > e.time()) {
            self.clear();
        }
        // Counts are strictly before the event, so a trade exactly
        // on a boundary belongs only to the interval starting there.
        self.prefix.push_back(self.totals);
        if let Event::Trade(_, side, _, n) = &e {
            self.totals[*side] += *n as u128;
        }
        self.bytes += e.bytes();
        self.events.push_back(Arc::new(e));
        while self.bytes > HISTORY_BYTES {
            if let Some(old) = self.events.pop_front() {
                self.prefix.pop_front();
                self.bytes -= old.bytes();
            } else {
                break;
            }
        }
    }
    pub(super) fn frame(&mut self, b: &BookCut, d: Depth) {
        self.push(Event::Frame(b.clone(), d, Mutex::default()));
    }
    pub(super) fn print(&mut self, t: u64, s: usize, p: i64, n: i64) {
        self.push(Event::Trade(t, s, p, n));
    }
    pub(super) fn covers(&self, r: &Sample, b: &BookCut, [l, h, x]: [u64; 3]) -> bool {
        l > 0
            && h > l
            && x > l
            && h.checked_add(x)
                .and_then(|span| r.start.at.checked_add(span))
                .is_some_and(|end| self.events.back().is_some_and(|event| event.time() >= end))
            && self.law.is_some()
            && self.events.front().is_some_and(|e| e.time() <= r.start.at)
            && r.start.price[1] - r.start.price[0] == b.price[1] - b.price[0]
    }
    fn index(&self, at: u64) -> usize {
        let (mut lo, mut hi) = (0, self.events.len());
        while lo < hi {
            let m = lo + (hi - lo) / 2;
            if self.events[m].time() < at {
                lo = m + 1
            } else {
                hi = m
            }
        }
        lo
    }
    pub(super) fn interval(
        &self,
        r: &Arc<Sample>,
        b: &BookCut,
        key: [u64; 3],
        deadline: Option<std::time::Instant>,
    ) -> Option<Arc<Sample>> {
        if !self.covers(r, b, key) {
            return None;
        }
        let [lag, h, x] = key;
        let end = r.start.at.checked_add(h + x)?;
        let mut lo = self.index(r.start.at);
        let limit = self.index(end);
        let boundary = Arc::downgrade(self.events.get(limit)?);
        while matches!(self.events.get(lo)?.as_ref(),Event::Trade(t,..) if *t==r.start.at) {
            lo += 1
        }
        let Event::Frame(start, _, cache) = self.events.get(lo)?.as_ref() else {
            return None;
        };
        if start.at != r.start.at {
            return None;
        }
        let mut working = r.start.working;
        for s in 0..2 {
            if let Some(px) = b.working[s] {
                let mapped = r.start.price[s].checked_add(px.checked_sub(b.price[s])?)?;
                if mapped <= 0 {
                    return None;
                }
                working[s] = Some(mapped);
            }
        }
        let cancel = b.cancel.filter(|&t| t < h);
        let amend = b.amend.filter(|&t| t < h);
        if let Some(view) = cache.lock().ok()?.as_ref()
            && view.boundary.ptr_eq(&boundary)
            && view.source.ptr_eq(&Arc::downgrade(r))
            && [view.row.lag, view.row.h, view.row.release_ns] == key
            && view.row.start.working == working
            && view.row.start.cancel == cancel
            && view.row.start.amend == amend
        {
            return Some(view.row.clone());
        }
        let mut row = r.alternate(self.law.as_deref()?, key).ok()?;
        row.start.working = working;
        row.start.cancel = cancel;
        row.start.amend = amend;
        row.end = Default::default();
        row.last = Default::default();
        row.service = Some(Default::default());
        row.exits = Default::default();
        row.leg = Default::default();
        row.release = Default::default();
        row.arrival = [false; 2];
        row.midpoint = [false; 2];
        row.exit_arrival = false;
        let mut book = start;
        for index in lo..=limit {
            if (index-lo) % 32 == 0 && deadline.is_some_and(|d| std::time::Instant::now() >= d) {
                return None;
            }
            let entry = &self.events[index];
            let t = entry.time();
            row.advance(t, book);
            if t >= end {
                break;
            }
            match entry.as_ref() {
                Event::Trade(_, s, p, n) => row.print(t, *s, *p, *n as f64, book.mid()),
                Event::Frame(frame, depth, _) => {
                    row.depth(t, |s, p| {
                        if let Some(v) = depth.get(&(s, p)) {
                            return *v;
                        }
                        if p == frame.price[s] {
                            return Some(frame.depth[s]);
                        }
                        let far = frame.levels[s].last()?.0;
                        if (p - far) * super::sign(s) < 0 {
                            return None;
                        }
                        Some(frame.levels[s].iter().find(|v| v.0 == p).map_or(0, |v| v.1))
                    });
                    book = frame;
                }
            }
        }
        if row.last.at == 0
            || (0..2).any(|s| {
                b.working[s].is_some()
                    && r.start.working[s] != working[s]
                    && row.leg[s][super::GRID - 1].outside
            })
        {
            return None;
        }
        let hold = r.start.at + h;
        for (i, begin) in [hold + lag, hold].into_iter().enumerate() {
            let offset = self.index(begin);
            for s in 0..2 {
                row.release[s].volume[i] = (self.prefix[limit][s] - self.prefix[offset][s]) as f64;
            }
        }
        let row = Arc::new(row);
        // Frames and their derived views have independent budgets.
        // Clones held by overlapping readers share the same reservation.
        let bytes = row.bytes() + std::mem::size_of::<View>();
        if let Ok(mut slot) = cache.try_lock() {
            *slot = None;
            if self.cached.try_update(Relaxed, Relaxed, |old|
                old.checked_add(bytes).filter(|&n| n <= HISTORY_BYTES)).is_ok()
            {
                *slot = Some(View { source: Arc::downgrade(r), boundary, row: row.clone(),
                    allocated: Arc::clone(&self.cached), bytes });
            }
        }
        Some(row)
    }
}
