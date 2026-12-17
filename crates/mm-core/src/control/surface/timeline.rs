//! One bounded, process-local event tape for all frozen origins. A cached
//! interval is a prefix reduction, never a rescaled completed observation.
use super::{BookCut, GRID, HISTORY_BYTES, Level, Sample, ServiceStep};
use super::projection::Projection;
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex, Weak, atomic::{AtomicUsize, Ordering::Relaxed}},
};

type Depth = BTreeMap<(usize, i64), Option<i64>>;
fn level_quantity(frame:&BookCut,depth:&Depth,s:usize,p:i64) -> Option<i64> {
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
    // The same best-to-worst ladder used by BookCut::visible_depth.
    // The far bound above distinguishes a covered gap from unknown depth.
    let levels = &frame.levels[s];
    let i = levels.partition_point(|&(px,_)| (px-p)*super::sign(s) > 0);
    Some(levels.get(i).filter(|v| v.0 == p).map_or(0, |v| v.1))
}

/// Everything derived from the tape (interval views, their spare columns,
/// aligned rows and continuations) shares one reservation of this size.
const DERIVED_BYTES: usize = 3 * HISTORY_BYTES;
/// One retained sample: the value and its two reference counts.
const ROW_BYTES: usize = std::mem::size_of::<Sample>() + 2 * std::mem::size_of::<usize>();

#[derive(Debug, Default)]
struct Shared {
    bytes: AtomicUsize,
    /// Origins currently retaining views or an aligned row.
    holders: AtomicUsize,
}
impl Shared {
    fn admit(&self, extra: usize) -> bool {
        self.bytes.try_update(Relaxed, Relaxed, |old|
            old.checked_add(extra).filter(|&n| n <= DERIVED_BYTES)).is_ok()
    }
    /// The reservation divided equally among the origins that hold part of
    /// it. An origin above its share gives up its least recently used pieces
    /// the next time it is read, so a new origin is never starved by others.
    fn share(&self) -> usize {
        DERIVED_BYTES / self.holders.load(Relaxed).max(1)
    }
}

/// Queue evolution at one price of one side. It depends on the tape, the
/// clocks and the command prefixes of its view, never on the slot it fills.
#[derive(Debug, Clone, Copy)]
struct Column {
    side: u8,
    price: i64,
    level: Level,
}

/// Every reduction of one tape interval under one pair of command prefixes.
/// The key is exactly what the reduction reads: the end witness, the origin
/// memory, the three clocks and both prefixes. Rows differ only in which
/// prices occupy their slots; `law` dates their coordinates.
#[derive(Debug)]
struct View {
    law: Weak<Projection>,
    boundary: Weak<Event>,
    memory: Arc<Vec<Vec<f64>>>,
    clocks: [u64; 3],
    cancel: Option<u64>,
    amend: Option<u64>,
    /// Complete samples, least recently used first. Never empty.
    rows: Vec<Arc<Sample>>,
    /// Columns of retired rows at prices no retained row holds, oldest first.
    columns: Vec<Column>,
}
impl View {
    fn spans(&self, boundary: &Weak<Event>, r: &Sample, key: [u64; 3]) -> bool {
        self.boundary.ptr_eq(boundary) && Arc::ptr_eq(&self.memory, &r.origin_memory) && self.clocks == key
    }
    fn level(&self, s: usize, price: i64) -> Option<Level> {
        for row in self.rows.iter().rev() {
            if let Some(j) = (0..row.start.anchors(s)).find(|&j| row.start.px(s, j) == price) {
                return Some(row.leg[s][j]);
            }
        }
        self.columns.iter().find(|c| usize::from(c.side) == s && c.price == price).map(|c| c.level)
    }
    /// Drop a row, keeping the columns no other row or column holds.
    fn retire(&mut self, i: usize) {
        let row = self.rows.remove(i);
        for s in 0..2 {
            for k in 0..row.start.anchors(s) {
                let price = row.start.px(s, k);
                if self.level(s, price).is_none() {
                    self.columns.push(Column { side: s as u8, price, level: row.leg[s][k] });
                }
            }
        }
    }
    /// Bytes this view alone keeps allocated. A row's origin memory and
    /// terminal ladder belong to the sample store and to the tape, which
    /// charge them to their own budgets. The rows of one view share a trace.
    fn cost(&self) -> usize {
        let mut bytes = std::mem::size_of::<Self>() + self.columns.len() * std::mem::size_of::<Column>();
        let mut counted: Option<&Arc<Vec<ServiceStep>>> = None;
        for row in &self.rows {
            bytes += ROW_BYTES;
            if let Some(trace) = &row.service && !counted.is_some_and(|prior| Arc::ptr_eq(prior, trace)) {
                bytes += trace.capacity() * std::mem::size_of::<ServiceStep>()
                    + std::mem::size_of::<Vec<ServiceStep>>() + 2 * std::mem::size_of::<usize>();
                counted = Some(trace);
            }
        }
        bytes
    }
}

/// What one origin frame retains for later decisions, least recently used
/// view first. Dropped with its frame when the tape moves past the origin.
#[derive(Debug)]
struct Origin {
    shared: Arc<Shared>,
    bytes: usize,
    views: Vec<View>,
}
impl Drop for Origin {
    fn drop(&mut self) {
        self.shared.bytes.fetch_sub(self.bytes, Relaxed);
        self.shared.holders.fetch_sub(1, Relaxed);
    }
}
impl Origin {
    fn new(shared: &Arc<Shared>) -> Self {
        shared.holders.fetch_add(1, Relaxed);
        Self { shared: Arc::clone(shared), bytes: 0, views: Vec::new() }
    }
    /// Give up the piece least likely to be asked for again: an older row
    /// of a view that keeps a newer one (its distinct columns stay), then
    /// the least recently used view, then the oldest spare column.
    fn evict(&mut self) -> bool {
        if let Some(view) = self.views.iter_mut().find(|view| view.rows.len() > 1) {
            view.retire(0);
        } else if self.views.len() > 1 {
            self.views.remove(0);
        } else if let Some(view) = self.views.first_mut().filter(|view| !view.columns.is_empty()) {
            view.columns.remove(0);
        } else if !self.views.is_empty() {
            self.views.clear();
        } else {
            return false;
        }
        true
    }
    /// Reserve exactly what is held, evicting until it fits this origin's
    /// share and the common reservation admits it. The newest row alone may
    /// exceed the share when many origins hold a part: only the common
    /// reservation can refuse it, so a crowded store degrades to one row
    /// per origin instead of none.
    fn settle(&mut self) {
        loop {
            let cost = self.views.iter().map(View::cost).sum::<usize>();
            let newest_only = matches!(self.views.as_slice(), [view] if view.rows.len() == 1 && view.columns.is_empty());
            if cost <= self.shared.share() || newest_only {
                if cost <= self.bytes {
                    self.shared.bytes.fetch_sub(self.bytes - cost, Relaxed);
                    self.bytes = cost;
                    return;
                }
                if self.shared.admit(cost - self.bytes) {
                    self.bytes = cost;
                    return;
                }
            }
            if !self.evict() { return; }
        }
    }
}

/// A stored path with some of its own columns moved to the slots one cut
/// asks for. One per source row: consecutive cuts ask for the same slots.
#[derive(Debug)]
struct Aligned {
    source: Arc<Sample>,
    request: ([[i64; 3]; 2], [Option<i64>; 2]),
    view: Arc<Sample>,
    shared: Arc<Shared>,
    bytes: usize,
}
impl Drop for Aligned {
    fn drop(&mut self) {
        self.shared.bytes.fetch_sub(self.bytes, Relaxed);
        self.shared.holders.fetch_sub(1, Relaxed);
    }
}

#[derive(Debug)]
struct RenewalView {
    key: (u64, u64, [i64;2], u64, [i64;2]),
    end: Weak<Event>,
    observed: super::Renewal,
    shared: Arc<Shared>,
}
impl Drop for RenewalView {
    fn drop(&mut self) {
        self.shared.bytes.fetch_sub(std::mem::size_of::<Self>(), Relaxed);
    }
}
/// Which limit refused historical work: the decision's wall deadline, read
/// on the budget's amortised schedule, or its work count.
pub(super) fn refusal(deadline: Option<std::time::Instant>) -> &'static str {
    if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
        "Unknown: conditional execution deadline"
    } else {
        "Unknown: historical work budget"
    }
}
#[derive(Debug)]
enum Event {
    // The origin cache is a vector holding at most one entry: this keeps the
    // event's size, and with it the number of events the tape holds.
    Frame(BookCut, Depth, Mutex<Vec<Origin>>, Mutex<Option<Box<RenewalView>>>),
    Trade(u64, usize, i64, i64, bool),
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
            + match self {
                Self::Frame(b, d, ..) => b.level_count() * 16 + d.len() * 64,
                Self::Trade(..) => 0,
            }
    }
}
#[derive(Default, Clone, Debug)]
pub(super) struct Timeline {
    pub(super) law: Option<Arc<Projection>>,
    events: imbl::Vector<Arc<Event>>,
    bytes: usize,
    shared: Arc<Shared>,
    aligned: Arc<Mutex<HashMap<usize, Aligned>>>,
}
impl Timeline {
    pub(super) fn clear(&mut self) {
        self.bytes = 0;
        self.events = Default::default();
    }
    fn push(&mut self, e: Event) {
        if self.events.back().is_some_and(|v| v.time() > e.time()) {
            self.clear();
        }
        self.bytes += e.bytes();
        self.events.push_back(Arc::new(e));
        while self.bytes > HISTORY_BYTES {
            if let Some(old) = self.events.pop_front() {
                self.bytes -= old.bytes();
            } else {
                break;
            }
        }
    }
    pub(super) fn frame(&mut self, b: &BookCut, d: Depth) {
        self.push(Event::Frame(b.clone(), d, Mutex::default(), Mutex::default()));
    }
    pub(super) fn print(&mut self, t: u64, s: usize, p: i64, n: i64, ordered: bool) {
        self.push(Event::Trade(t, s, p, n, ordered));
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
    // The continuation observation starts strictly after the service
    // interval [H,H+R). No event contributes to both service windows.
    pub(super) fn continuation(&self, row: &Sample, deadline: Option<std::time::Instant>,
        work: &mut dyn crate::control::inventory::SolverWork)
        -> crate::Result<Option<super::Renewal>>
    {
        let Some(start) = row.start.at.checked_add(row.h).and_then(|h| h.checked_add(row.release_ns))
            else { return Ok(None) };
        let Some(end) = start.checked_add(row.release_ns) else { return Ok(None) };
        if self.events.front().is_none_or(|e| e.time() > start)
            || self.events.back().is_none_or(|e| e.time() < end) { return Ok(None); }
        let (lo, hi) = (self.index(start), self.index(end));
        let key = (start,end,row.last.price,row.lag,row.last.depth);
        let boundary = Arc::downgrade(&self.events[hi]);
        let mut origin = self.index(row.start.at);
        while matches!(self.events.get(origin).map(AsRef::as_ref),Some(Event::Trade(t,..)) if *t == row.start.at) {
            origin += 1;
        }
        let cache = match self.events.get(origin).map(AsRef::as_ref) {
            Some(Event::Frame(b,_,_,cache)) if b.at == row.start.at => Some(cache),
            _ => None,
        };
        if let Some(slot) = cache.and_then(|c| c.try_lock().ok())
            && let Some(view) = slot.as_ref()
            && view.key == key && view.end.ptr_eq(&boundary)
        {
            work.charge(1)?;
            return Ok(Some(view.observed));
        }
        work.charge(1)?;
        let mut next = super::Renewal::default();
        // A replacement joins behind the displayed quantity at T+L.
        // Never transfer a prior depth minimum or pre-arrival service.
        next.entry = row.last.depth.map(Some);
        for (offset, event) in self.events.focus().narrow(lo..hi).into_iter().enumerate() {
            // The budget reads the wall deadline on its own amortised
            // schedule as the scan is charged, one block of events at a time.
            if offset % 32 == 0 && let Err(reason) = work.charge((hi-lo-offset).min(32)) {
                return Err(if deadline.is_some_and(|t| std::time::Instant::now() >= t) {
                    "Unknown: conditional execution deadline".into()
                } else { reason });
            }
            match event.as_ref() {
                Event::Trade(t,s,p,n,ordered) => {
                    next.volume[*s] += *n as f64;
                    let age = *t-start;
                    next.tails[*s].record_carry(age,*s,*p,row.last.price[*s],*n as f64,*ordered);
                    if age < row.lag {
                        // Need a new depth observation after intervening service.
                        next.entry[*s] = None;
                    } else {
                        next.fresh[*s].record_carry(age,*s,*p,row.last.price[*s],*n as f64,*ordered);
                    }
                }
                Event::Frame(b,depth,..) => {
                    for side in 0..2 {
                        // Once vanished, later displayed size joins behind the survivor.
                        let tail = &mut next.tails[side];
                        let size = level_quantity(b,depth,side,row.last.price[side]);
                        if b.at-start < row.lag {
                            let passive = (row.last.price[side]-b.price[1-side])*super::sign(side) < 0;
                            next.entry[side] = size.filter(|_| passive);
                        } else {
                            next.fresh[side].pending.observe(size);
                        }
                        match size {
                            Some(q) => tail.pending.observe(Some(q)),
                            None => { tail.carry_gap_at.get_or_insert(tail.carry.at); }
                        }
                        let loss = (b.mid()-row.last.mid()) * super::sign(side) as f64;
                        next.mark_loss[side] = loss;
                    }
                }
            }
        }
        if let Some(mut slot) = cache.and_then(|c| c.try_lock().ok()) {
            *slot = None;
            if self.shared.admit(std::mem::size_of::<RenewalView>()) {
                *slot = Some(Box::new(RenewalView {key,end:boundary,observed:next,
                    shared: Arc::clone(&self.shared)}));
            }
        }
        Ok(Some(next))
    }
    /// First and last event times, when a law is bound and events are held.
    pub(super) fn extent(&self) -> Option<(u64, u64)> {
        self.law.as_ref()?;
        Some((self.events.front()?.time(), self.events.back()?.time()))
    }
    /// A stored path with columns of its own moved into the slots `b` asks
    /// for (`build`). The result depends on the path, the structural offsets
    /// and the working offsets of the cut, and is kept until one of them
    /// differs or the path leaves the sample store.
    pub(super) fn aligned(&self, source: &Arc<Sample>, b: &BookCut, build: impl FnOnce() -> Sample) -> Arc<Sample> {
        let request = (b.structure, [0, 1].map(|s| b.working[s].map(|p| p - b.price[s])));
        let id = Arc::as_ptr(source) as usize;
        let mut slot = self.aligned.try_lock().ok();
        if let Some(entry) = slot.as_ref().and_then(|map| map.get(&id)) && entry.request == request {
            return entry.view.clone();
        }
        let view = Arc::new(build());
        if let Some(map) = slot.as_mut() {
            // The entry pins its source, so an address names one path only.
            map.remove(&id);
            // The copy shares its trace, origin memory and ladders with
            // the stored path.
            let bytes = ROW_BYTES + std::mem::size_of::<Aligned>();
            if self.shared.admit(bytes) {
                self.shared.holders.fetch_add(1, Relaxed);
                map.insert(id, Aligned {
                    source: source.clone(), request, view: view.clone(),
                    shared: Arc::clone(&self.shared), bytes,
                });
            }
        }
        view
    }
    /// Release aligned rows whose path only this cache still holds.
    pub(super) fn release_aligned(&self) {
        if let Ok(mut map) = self.aligned.try_lock() {
            map.retain(|_, entry| Arc::strong_count(&entry.source) > 1);
        }
    }
    pub(super) fn interval(
        &self,
        r: &Sample,
        b: &BookCut,
        key: [u64; 3],
        deadline: Option<std::time::Instant>,
        work: &mut dyn crate::control::inventory::SolverWork,
    ) -> Result<Option<Arc<Sample>>, &'static str> {
        // A refused scan must never look like an absent historical origin.
        let mut refused = false;
        let view = self.interval_view(r, b, key, |units| {
            if work.charge(units).is_err() {
                refused = true;
                return None;
            }
            Some(())
        });
        if refused { Err(refusal(deadline)) } else { Ok(view) }
    }

    fn interval_view(
        &self, r: &Sample, b: &BookCut, key: [u64;3],
        mut charge: impl FnMut(usize) -> Option<()>,
    ) -> Option<Arc<Sample>> {
        charge(1)?;
        if !self.covers(r, b, key) {
            return None;
        }
        let [lag, h, x] = key;
        let end = r.start.at.checked_add(h + x)?;
        let mut lo = self.index(r.start.at);
        let limit = self.index(end);
        let boundary = Arc::downgrade(self.events.get(limit)?);
        while matches!(self.events.get(lo)?.as_ref(),Event::Trade(t,..) if *t==r.start.at) {
            charge(1)?;
            lo += 1
        }
        let Event::Frame(start, _, cache, _) = self.events.get(lo)?.as_ref() else {
            return None;
        };
        if start.at != r.start.at {
            return None;
        }
        // Only map the requested live offsets. A retired historical
        // working price is not a candidate in the current decision.
        // Relative price offsets are frozen over the entire interval.
        let mut frame = r.start.clone();
        frame.structure = b.structure;
        frame.working = [None; 2];
        for s in 0..2 {
            if let Some(px) = b.working[s] {
                let mapped = r.start.price[s].checked_add(px.checked_sub(b.price[s])?)?;
                if mapped <= 0 {
                    return None;
                }
                frame.working[s] = Some(mapped);
            }
        }
        let working = frame.working;
        let anchors = [frame.anchors(0), frame.anchors(1)];
        let mut prices = [[0; GRID]; 2];
        for s in 0..2 {
            for k in 0..anchors[s] {
                prices[s][k] = frame.px(s, k);
                if prices[s][k] <= 0 { return None; }
            }
        }
        let cancel = b.cancel.filter(|&t| t < h);
        let amend = b.amend.filter(|&t| t < h);
        let law = Arc::downgrade(self.law.as_ref()?);
        // Hawkes coordinates depend on the origin, law and time grid, the
        // service trace on the event prefix and the clocks. Only the queue
        // columns depend on command prefixes and prices.
        let mut found = [[None::<Level>; GRID]; 2];
        let mut base = None;
        let mut coordinates = None;
        let mut trace = None;
        if let Ok(mut slot) = cache.try_lock() {
            if let Some(origin) = slot.first_mut() {
                for view in origin.views.iter().filter(|view| view.spans(&boundary, r, key)) {
                    let Some(newest) = view.rows.last() else { continue };
                    if view.law.ptr_eq(&law) { coordinates = Some(newest.x); }
                    if trace.is_none() { trace = newest.service.clone(); }
                }
                let mut hit = None;
                if let Some(i) = origin.views.iter().position(|view| view.spans(&boundary, r, key)
                    && view.cancel == cancel && view.amend == amend)
                {
                    origin.views[i..].rotate_left(1);
                    if let Some(view) = origin.views.last_mut() {
                        // The same slots under the same law: the reduction itself.
                        if view.law.ptr_eq(&law) && let Some(j) = view.rows.iter().position(|row|
                            row.start.working == working && row.start.structure == b.structure)
                        {
                            view.rows[j..].rotate_left(1);
                            hit = view.rows.last().cloned();
                        } else {
                            base = view.rows.last().cloned();
                            for s in 0..2 {
                                for k in 0..anchors[s] {
                                    found[s][k] = view.level(s, prices[s][k]);
                                }
                            }
                        }
                    }
                }
                // Shrink to the current share only after this request has
                // marked what it uses as the most recent.
                origin.settle();
                if hit.is_some() { return hit; }
            }
            if slot.first().is_some_and(|origin| origin.views.is_empty()) { slot.clear(); }
        }
        if let Some(own) = base.as_ref().and_then(|base| base.service.clone()) { trace = Some(own); }
        let same_clock = r.projected && [r.lag, r.h, r.release_ns] == key;
        let reusable = coordinates.or_else(|| same_clock.then_some(r.x));
        // Every requested price already has its column: a slot permutation
        // changes no event or queue evolution, so nothing is replayed.
        if let Some(base) = base.as_ref().filter(|_|
            (0..2).all(|s| found[s][..anchors[s]].iter().all(Option::is_some)))
        {
            let mut row = if let Some(x) = reusable {
                let mut copy = base.as_ref().clone();
                copy.x = x;
                copy.start.qr.copy_from_slice(&x[..5]);
                copy
            } else {
                base.alternate(self.law.as_deref()?, key).ok()?.0
            };
            row.start.structure = b.structure;
            row.start.working = working;
            for s in 0..2 {
                for k in 0..GRID {
                    row.leg[s][k] = found[s][k].unwrap_or_default();
                }
            }
            return self.store_interval(cache, boundary, law, row);
        }
        // Coordinates depend on origin memory, law and clocks, never
        // on the requested working offset or command prefixes. Projected
        // rows already carry the current law's exact same-clock integral.
        let mut row = if let Some(x) = reusable {
            let mut copy = r.clone();
            copy.lag = lag;
            copy.h = h;
            copy.release_ns = key[2];
            copy.x = x;
            copy.start.qr.copy_from_slice(&copy.x[..5]);
            copy
        } else {
            r.alternate(self.law.as_deref()?, key).ok()?.0
        };
        row.start.structure = b.structure;
        row.start.working = working;
        let price = |_: &BookCut,s:usize,k:usize| prices[s][k];
        row.start.cancel = cancel;
        row.start.amend = amend;
        row.end = Default::default();
        row.last = Default::default();
        // Public prints, midpoint and age depend only on this event prefix
        // and the three clocks. Rebuild price and command columns, but never
        // append the same prints to an already complete trace.
        row.service = trace.is_none().then(Default::default);
        row.exits = Default::default();
        row.leg = Default::default();
        row.release = Default::default();
        row.arrival_mid = 0.;
        row.arrival = [false; 2];
        row.midpoint = [false; 2];
        row.exit_arrival = false;
        // Snapshot each command and horizon boundary once, using
        // the last book strictly before it. Most events change none.
        let amend_at = amend.unwrap_or(lag);
        let mut times = [lag, lag+(h-lag)/2, amend_at, amend_at+(h-amend_at)/2,
            cancel.unwrap_or(lag), h, h+lag, h+x];
        times.sort_unstable();
        let mut next = 0;
        // Physical queue service depends on price and prefix clocks,
        // not on a slot number. Evaluate only unique prices no kept column
        // covers. Copy complete columns after advance() has frozen all boundaries.
        let mut active = [0u16;2];
        let mut copies = [[None; GRID];2];
        for s in 0..2 {
            for k in 0..anchors[s] {
                let px = prices[s][k];
                if let Some(j) = (0..k).find(|&j| prices[s][j] == px) {
                    copies[s][k] = Some(j);
                } else if found[s][k].is_none() {
                    active[s] |= 1u16 << k;
                }
            }
        }
        let events = limit.checked_sub(lo)?.checked_add(1)?;
        let mut book = start;
        // Sequential leaf traversal avoids re-descending the persistent
        // tree for every event of every overlapping interval.
        for (offset,entry) in self.events.focus().narrow(lo..=limit).into_iter().enumerate() {
            // Only cache misses materialize the tape, the end witness
            // included. The work budget reads the wall deadline on its own
            // amortised schedule as each block of events is charged.
            if offset % 32 == 0 { charge((events - offset).min(32))?; }
            let t = entry.time();
            let age = t - r.start.at;
            if next < times.len() && age >= times[next] {
                row.advance(t, book);
                while next < times.len() && age >= times[next] { next += 1; }
            }
            if t >= end {
                break;
            }
            match entry.as_ref() {
                Event::Trade(_, s, p, n, ordered) => row.print_at(t, *s, *p, *n as f64, book.mid(),*ordered,price,active),
                Event::Frame(frame, depth, ..) => {
                    row.depth_at(t, |s,_,p| level_quantity(frame,depth,s,p),price,active);
                    book = frame;
                }
            }
        }
        if row.last.at == 0 { return None; }
        if trace.is_some() { row.service = trace; }
        for s in 0..2 {
            for k in 0..anchors[s] {
                if let Some(j) = copies[s][k] {
                    row.leg[s][k] = row.leg[s][j];
                } else if active[s] & (1u16 << k) == 0 {
                    row.leg[s][k] = found[s][k]?;
                }
            }
        }
        // print_at already counted [H,H+R) and [H+lag,H+R) on
        // the same pass as its queue traces, including equal-time prints.
        self.store_interval(cache,boundary,law,row)
    }

    /// Retain a reduction for later decisions on the same origin, within
    /// the origin's share of the common reservation.
    fn store_interval(&self, cache: &Mutex<Vec<Origin>>, boundary: Weak<Event>, law: Weak<Projection>, row: Sample)
        -> Option<Arc<Sample>>
    {
        let row = Arc::new(row);
        if let Ok(mut slot) = cache.try_lock() {
            if slot.is_empty() { slot.push(Origin::new(&self.shared)); }
            if let Some(origin) = slot.first_mut() {
                let key = [row.lag, row.h, row.release_ns];
                match origin.views.iter().position(|view| view.spans(&boundary, &row, key)
                    && view.cancel == row.start.cancel && view.amend == row.start.amend)
                {
                    Some(i) => origin.views[i..].rotate_left(1),
                    None => origin.views.push(View {
                        law: law.clone(), boundary, memory: row.origin_memory.clone(), clocks: key,
                        cancel: row.start.cancel, amend: row.start.amend,
                        rows: Vec::new(), columns: Vec::new(),
                    }),
                }
                if let Some(view) = origin.views.last_mut() {
                    if !view.law.ptr_eq(&law) {
                        // Rows of an earlier law carry its coordinates.
                        // Their columns do not depend on the law.
                        while !view.rows.is_empty() { view.retire(0); }
                        view.law = law;
                    }
                    view.rows.retain(|old| old.start.working != row.start.working
                        || old.start.structure != row.start.structure);
                    view.columns.retain(|c| !(0..row.start.anchors(usize::from(c.side)))
                        .any(|k| row.start.px(usize::from(c.side), k) == c.price));
                    view.rows.push(row.clone());
                }
                origin.settle();
            }
            if slot.first().is_some_and(|origin| origin.views.is_empty()) { slot.clear(); }
        }
        Some(row)
    }
}
